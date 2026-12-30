//! Those functions of libtss2-esys that systemd calls, over [`Esys`], for tpm2-tss' own tests: see `tests/upstream.rs`. Never installed.
//!
//! The structures of C are written and read by tpm2-tss' libtss2-mu, which the tests load anyway. So this needs none of their definitions, and does not
//! check our marshalling with itself.

#![allow(clippy::missing_safety_doc, non_snake_case)]

mod common;

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::mem::zeroed;
use std::ptr::null_mut;
use std::rc::Rc;

use common::capability_data;
use sd_basic::memory_util::Erased;
use sd_driver::tcti::Transport;
use sd_tpm2::tss::esys::{Esys, Result, Tr};
use sd_tpm2::tss::mu::{
    Marshal, Reader, Unmarshal, marshal_2b, put_digest_list, put_u32, unmarshal_2b,
};
use sd_tpm2::tss::*;

type Void = *const c_void;
type Out = *mut *mut c_void;
type MarshalFn = unsafe extern "C" fn(Void, *mut u8, usize, *mut usize) -> u32;
type UnmarshalFn = unsafe extern "C" fn(*const u8, usize, *mut usize, *mut c_void) -> u32;

unsafe extern "C" {
    fn Tss2_MU_TPM2B_NV_PUBLIC_Marshal(src: Void, out: *mut u8, size: usize, at: *mut usize)
    -> u32;
    fn Tss2_MU_TPM2B_NV_PUBLIC_Unmarshal(
        data: *const u8,
        size: usize,
        at: *mut usize,
        dest: *mut c_void,
    ) -> u32;
    fn Tss2_MU_TPM2B_PUBLIC_Marshal(src: Void, out: *mut u8, size: usize, at: *mut usize) -> u32;
    fn Tss2_MU_TPM2B_PUBLIC_Unmarshal(
        data: *const u8,
        size: usize,
        at: *mut usize,
        dest: *mut c_void,
    ) -> u32;
    fn Tss2_MU_TPM2B_SENSITIVE_CREATE_Marshal(
        src: Void,
        out: *mut u8,
        size: usize,
        at: *mut usize,
    ) -> u32;
    fn Tss2_MU_TPM2B_SENSITIVE_Marshal(src: Void, out: *mut u8, size: usize, at: *mut usize)
    -> u32;
    fn Tss2_MU_TPML_DIGEST_Marshal(src: Void, out: *mut u8, size: usize, at: *mut usize) -> u32;
    fn Tss2_MU_TPML_DIGEST_Unmarshal(
        data: *const u8,
        size: usize,
        at: *mut usize,
        dest: *mut c_void,
    ) -> u32;
    fn Tss2_MU_TPML_DIGEST_VALUES_Marshal(
        src: Void,
        out: *mut u8,
        size: usize,
        at: *mut usize,
    ) -> u32;
    fn Tss2_MU_TPML_PCR_SELECTION_Marshal(
        src: Void,
        out: *mut u8,
        size: usize,
        at: *mut usize,
    ) -> u32;
    fn Tss2_MU_TPML_PCR_SELECTION_Unmarshal(
        data: *const u8,
        size: usize,
        at: *mut usize,
        dest: *mut c_void,
    ) -> u32;
    fn Tss2_MU_TPMS_CAPABILITY_DATA_Unmarshal(
        data: *const u8,
        size: usize,
        at: *mut usize,
        dest: *mut c_void,
    ) -> u32;
    fn Tss2_MU_TPMS_CONTEXT_Marshal(src: Void, out: *mut u8, size: usize, at: *mut usize) -> u32;
    fn Tss2_MU_TPMS_CONTEXT_Unmarshal(
        data: *const u8,
        size: usize,
        at: *mut usize,
        dest: *mut c_void,
    ) -> u32;
    fn Tss2_MU_TPMT_PUBLIC_PARMS_Marshal(
        src: Void,
        out: *mut u8,
        size: usize,
        at: *mut usize,
    ) -> u32;
    fn Tss2_MU_TPMT_SIGNATURE_Marshal(src: Void, out: *mut u8, size: usize, at: *mut usize) -> u32;
    fn Tss2_MU_TPMT_SIGNATURE_Unmarshal(
        data: *const u8,
        size: usize,
        at: *mut usize,
        dest: *mut c_void,
    ) -> u32;
    fn Tss2_MU_TPMT_SIG_SCHEME_Marshal(src: Void, out: *mut u8, size: usize, at: *mut usize)
    -> u32;
    fn Tss2_MU_TPMT_SYM_DEF_Marshal(src: Void, out: *mut u8, size: usize, at: *mut usize) -> u32;
    fn Tss2_MU_TPMT_SYM_DEF_OBJECT_Marshal(
        src: Void,
        out: *mut u8,
        size: usize,
        at: *mut usize,
    ) -> u32;
    fn Tss2_MU_TPMT_TK_VERIFIED_Marshal(
        src: Void,
        out: *mut u8,
        size: usize,
        at: *mut usize,
    ) -> u32;
    fn Tss2_MU_TPMT_TK_VERIFIED_Unmarshal(
        data: *const u8,
        size: usize,
        at: *mut usize,
        dest: *mut c_void,
    ) -> u32;
    fn Tss2_Sys_GetContextSize(max_command_size: usize) -> usize;
    fn Tss2_Sys_Initialize(
        context: *mut c_void,
        size: usize,
        tcti: *mut CTcti,
        abi: *const [u32; 4],
    ) -> u32;
}

const ESYS_TR_PASSWORD: u32 = 0xff;
const ESYS_TR_NONE: u32 = 0xfff;
const ESYS_TR_RH_FIRST: u32 = 0x101;
const ESYS_TR_RH_LAST: u32 = 0x10d;
const ESYS_TR_PCR31: u32 = 31;
/// Where tpm2-tss begins to count as well
const FIRST_OBJECT: u32 = 0x40_0000;
const BAD_REFERENCE: Tss2Rc = Tss2Rc(0x7_0005);
/// More than any structure of the TPM needs in C
const STRUCTURE_SIZE: usize = 0x8000;

/// `TSS2_TCTI_CONTEXT_COMMON_V1`, as far as it is needed
#[repr(C)]
pub struct CTcti {
    magic: u64,
    version: u64,
    transmit: Option<unsafe extern "C" fn(*mut CTcti, usize, *const u8) -> u32>,
    receive: Option<unsafe extern "C" fn(*mut CTcti, *mut usize, *mut u8, i32) -> u32>,
}

/// The transport of a test, which keeps it until the end
struct Borrowed(*mut CTcti);

impl Transport for Borrowed {
    fn transmit(&mut self, command: &[u8]) -> std::result::Result<(), u32> {
        // SAFETY: its own function, and a command of this size.
        let rc = unsafe { (*self.0).transmit.unwrap()(self.0, command.len(), command.as_ptr()) };
        if rc == 0 { Ok(()) } else { Err(rc) }
    }

    fn receive(&mut self, timeout: i32) -> std::result::Result<Erased, u32> {
        let mut response = Erased::from(vec![0; TPM2_MAX_RESPONSE_SIZE]);
        let mut n = response.len();
        // SAFETY: its own function, and a buffer of this size.
        let rc = unsafe {
            (*self.0).receive.unwrap()(self.0, &raw mut n, response.as_mut_ptr(), timeout)
        };
        if rc != 0 {
            return Err(rc);
        }
        Ok(Erased::from(response[..n].to_vec()))
    }

    fn cancel(&mut self) -> std::result::Result<(), u32> {
        unsupported("cancel()")
    }

    fn set_locality(&mut self, _locality: u8) -> std::result::Result<(), u32> {
        unsupported("set_locality()")
    }
}

fn check(rc: u32) -> Result<()> {
    if rc == 0 { Ok(()) } else { Err(Tss2Rc(rc)) }
}

/// `RSRC_NODE_T` up to where the type is, which is all that the tests look at.
#[repr(C)]
pub struct Node {
    id: u32,
    auth: [u8; 66],
    handle: u32,
    name_size: u16,
    name: [u8; TPM2B_NAME_MAX],
    kind: u32,
    rest: [u8; 4096],
}

/// `ESYS_CONTEXT`
pub struct Context {
    esys: Rc<Esys>,
    tcti: *mut CTcti,
    sys: *mut c_void,
    objects: BTreeMap<u32, Rc<Tr>>,
    /// The tests may change them, so they stay where they are.
    nodes: BTreeMap<u32, Box<Node>>,
    /// How often an object of `Esys_TR_FromTPMPublic()` has to be closed
    uses: BTreeMap<u32, usize>,
    /// Sessions that are only in a context of the TPM, by their handles. systemd saves nothing but keys, and ours cannot write a session: so this
    /// keeps it, and only the TPM saves and loads it.
    saved: BTreeMap<u32, Rc<Tr>>,
    next: u32,
}

impl Context {
    /// A copy, so that the arguments of its functions can change the rest.
    fn esys(&self) -> Rc<Esys> {
        self.esys.clone()
    }

    /// Hierarchies and PCRs are there from the start. They stay, as they may get an authValue.
    fn tr(&mut self, id: u32) -> Result<Rc<Tr>> {
        let handle = match id {
            0..=ESYS_TR_PCR31 => id,
            ESYS_TR_RH_FIRST..=ESYS_TR_RH_LAST => 0x4000_0000 + (id - 0x100),
            _ => {
                if let Some(tr) = self.objects.get(&id) {
                    return Ok(tr.clone());
                }
                let made_by_test = self.nodes.get(&id).ok_or(Tss2Rc::ESYS_BAD_TR)?;
                return Ok(Rc::new(Tr::permanent(made_by_test.handle)));
            }
        };
        let tr = self.objects.entry(id);
        Ok(tr.or_insert_with(|| Rc::new(Tr::permanent(handle))).clone())
    }

    fn optional(&mut self, id: u32) -> Result<Option<Rc<Tr>>> {
        match id {
            ESYS_TR_NONE => Ok(None),
            ESYS_TR_PASSWORD => Ok(Some(Rc::new(Tr::password()))),
            _ => self.tr(id).map(Some),
        }
    }

    fn sessions(&mut self, ids: [u32; 3]) -> Result<[Option<Rc<Tr>>; 3]> {
        let [a, b, c] = ids;
        Ok([self.optional(a)?, self.optional(b)?, self.optional(c)?])
    }

    fn add(&mut self, tr: impl Into<Rc<Tr>>) -> u32 {
        self.next += 1;
        self.objects.insert(self.next, tr.into());
        self.next
    }

    /// A command without sessions, past ours
    fn directly(&mut self, code: u32, parameters: &[u8]) -> Result<Vec<u8>> {
        let mut command = TPM2_ST_NO_SESSIONS.to_be_bytes().to_vec();
        put_u32(&mut command, 10 + parameters.len() as u32);
        put_u32(&mut command, code);
        command.extend(parameters);
        let mut transport = Borrowed(self.tcti);
        loop {
            transport.transmit(&command).map_err(Tss2Rc)?;
            let response = transport.receive(-1).map_err(Tss2Rc)?;
            match response[6..10] {
                [0, 0, 0, 0] => return Ok(response[10..].to_vec()),
                [0, 0, 9, 0x08 | 0x0a | 0x22] => {}
                [a, b, c, d] => return Err(Tss2Rc(u32::from_be_bytes([a, b, c, d]))),
                _ => unreachable!(),
            }
        }
    }
}

/// What `marshal` makes of a structure of C.
unsafe fn bytes(marshal: MarshalFn, structure: Void) -> Result<Vec<u8>> {
    let mut out = vec![0; STRUCTURE_SIZE];
    let mut n = 0;
    // SAFETY: the caller has the structure that belongs to this function.
    check(unsafe { marshal(structure, out.as_mut_ptr(), out.len(), &raw mut n) })?;
    out.truncate(n);
    Ok(out)
}

unsafe fn read<T: Unmarshal>(marshal: MarshalFn, structure: Void) -> Result<T> {
    // SAFETY: as the caller says.
    let data = unsafe { bytes(marshal, structure) }?;
    Reader::new(&data).get()
}

/// The same for one that begins with its size
unsafe fn read_2b<T: Unmarshal>(marshal: MarshalFn, structure: Void) -> Result<T> {
    // SAFETY: as the caller says.
    let data = unsafe { bytes(marshal, structure) }?;
    unmarshal_2b(&mut Reader::new(&data))
}

/// A `TPM2B` of plain bytes, for which no pointer is as good as none
unsafe fn plain(structure: Void) -> Vec<u8> {
    if structure.is_null() {
        return Vec::new();
    }
    // SAFETY: it begins with its size.
    unsafe {
        let size = structure.cast::<u16>().read();
        std::slice::from_raw_parts(structure.cast::<u8>().add(2), size.into()).to_vec()
    }
}

/// Memory that the caller gives to `Esys_Free()`
fn allocate() -> *mut c_void {
    // SAFETY: always sound.
    unsafe { libc::calloc(1, STRUCTURE_SIZE) }
}

unsafe fn put<T>(out: *mut T, value: T) {
    if !out.is_null() {
        // SAFETY: a variable of the caller.
        unsafe { out.write(value) };
    }
}

unsafe fn put_plain(out: Out, data: &[u8]) {
    let p = allocate();
    // SAFETY: there is more room than any of them needs.
    unsafe {
        p.cast::<u16>().write(data.len() as u16);
        data.as_ptr().copy_to(p.cast::<u8>().add(2), data.len());
        put(out, p);
    }
}

unsafe fn put_structure(out: Out, unmarshal: UnmarshalFn, data: &[u8]) -> Result<()> {
    let p = allocate();
    let mut n = 0;
    // SAFETY: as the caller says, and there is more room than any of them needs.
    unsafe {
        check(unmarshal(data.as_ptr(), data.len(), &raw mut n, p))?;
        put(out, p);
    }
    Ok(())
}

/// A test that wants what we do not have must not take silence for an answer.
fn unsupported(what: &str) -> ! {
    eprintln!("esys_interface: {what} is not supported");
    std::process::exit(3)
}

fn run(c: *mut Context, f: impl FnOnce(&mut Context) -> Result<()>) -> u32 {
    // SAFETY: Esys_Initialize() has made it.
    let Some(c) = (unsafe { c.as_mut() }) else {
        return BAD_REFERENCE.0;
    };
    f(c).map_or_else(|rc| rc.0, |()| 0)
}

macro_rules! export {
    ($(fn $name:ident($c:ident $(, $p:ident: $t:ty)* $(,)?) $body:block)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(c: *mut Context, $($p: $t),*) -> u32 {
            #[allow(unused_unsafe)]
            // SAFETY: the arguments are those of the function of this name.
            run(c, |$c| unsafe { $body })
        }
    )*};
}

/// The sessions as our functions want them
macro_rules! s {
    ($c:ident, $a:ident, $b:ident, $d:ident) => {
        $c.sessions([$a, $b, $d])?.each_ref().map(|s| s.as_deref())
    };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Esys_Initialize(
    out: *mut *mut Context,
    tcti: *mut CTcti,
    _abi: Void,
) -> u32 {
    if out.is_null() || tcti.is_null() {
        return BAD_REFERENCE.0;
    }
    let context = Box::new(Context {
        esys: Rc::new(Esys::new(tcti::over(Box::new(Borrowed(tcti))))),
        tcti,
        sys: null_mut(),
        objects: BTreeMap::new(),
        nodes: BTreeMap::new(),
        uses: BTreeMap::new(),
        saved: BTreeMap::new(),
        next: FIRST_OBJECT,
    });
    // SAFETY: a variable of the caller.
    unsafe { out.write(Box::into_raw(context)) };
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Esys_Finalize(context: *mut *mut Context) {
    // SAFETY: what Esys_Initialize() has made, once.
    unsafe {
        if !context.is_null() && !(*context).is_null() {
            let context = Box::from_raw(context.replace(null_mut()));
            libc::free(context.sys);
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Esys_Free(p: *mut c_void) {
    // SAFETY: from allocate().
    unsafe { libc::free(p) };
}

unsafe fn sensitive_create(structure: Void) -> Result<TpmsSensitiveCreate> {
    // SAFETY: as the caller says.
    let data = unsafe { bytes(Tss2_MU_TPM2B_SENSITIVE_CREATE_Marshal, structure) }?;
    let mut r = Reader::new(&data);
    r.u16()?;
    Ok(TpmsSensitiveCreate {
        user_auth: r.tpm2b(TPM2B_AUTH_MAX)?.into(),
        data: r.tpm2b(TPM2B_SENSITIVE_DATA_MAX)?.into(),
    })
}

/// Ours are always created with neither.
unsafe fn no_creation_data(outside_info: Void, creation_pcr: Void) {
    if creation_pcr.is_null() {
        unsupported("NULL instead of a structure");
    }
    // SAFETY: both begin with a count.
    if unsafe { !plain(outside_info).is_empty() || creation_pcr.cast::<u32>().read() != 0 } {
        unsupported("creation data");
    }
}

unsafe fn put_public(out: Out, public: &TpmtPublic) -> Result<()> {
    // SAFETY: as the caller says.
    unsafe { put_structure(out, Tss2_MU_TPM2B_PUBLIC_Unmarshal, &marshal_2b(public)) }
}

unsafe fn put_attestation(
    attest: Out,
    signature: Out,
    result: (Vec<u8>, TpmtSignature),
) -> Result<()> {
    // SAFETY: as the caller says.
    unsafe {
        put_plain(attest, &result.0);
        put_structure(
            signature,
            Tss2_MU_TPMT_SIGNATURE_Unmarshal,
            &result.1.to_bytes(),
        )
    }
}

export! {
    // Two private functions. The tests get an object with the first, and look at its name with the second.
    fn esys_CreateResourceObject(c, id: u32, out: *mut *mut Node) {
        let node = c.nodes.entry(id).or_insert_with(|| Box::new(unsafe { zeroed() }));
        put(out, &raw mut **node);
        Ok(())
    }

    fn esys_GetResourceObject(c, id: u32, out: *mut *mut Node) {
        let tr = c.tr(id)?;
        let node = c.nodes.entry(id).or_insert_with(|| Box::new(unsafe { zeroed() }));
        let name = tr.name();
        node.id = id;
        node.handle = tr.handle();
        node.name_size = name.len() as u16;
        node.name[..name.len()].copy_from_slice(&name);
        put(out, &raw mut **node);
        Ok(())
    }

    fn Esys_GetTcti(c, out: *mut *mut CTcti) {
        put(out, c.tcti);
        Ok(())
    }

    // The tests look with it whether a case has left something behind. It is only made of the transport.
    fn Esys_GetSysContext(c, out: Out) {
        if c.sys.is_null() {
            let size = Tss2_Sys_GetContextSize(0);
            c.sys = libc::calloc(1, size);
            check(Tss2_Sys_Initialize(c.sys, size, c.tcti, &[1, 2, 1, 108]))?;
        }
        put(out, c.sys);
        Ok(())
    }

    fn Esys_Startup(c, startup_type: u16) {
        c.esys().startup(startup_type)
    }

    fn Esys_GetCapability(c, a: u32, b: u32, d: u32, capability: u32, property: u32, count: u32, more: *mut u8, out: Out) {
        if [a, b, d] != [ESYS_TR_NONE; 3] {
            unsupported("a session for GetCapability");
        }
        let (more_data, data) = c.esys().get_capability(capability, property, count)?;
        put(more, more_data.into());
        put_structure(out, Tss2_MU_TPMS_CAPABILITY_DATA_Unmarshal, &capability_data(capability, &data))
    }

    fn Esys_GetRandom(c, a: u32, b: u32, d: u32, n: u16, out: Out) {
        let random = c.esys().get_random(s!(c, a, b, d), n)?;
        put_plain(out, &random);
        Ok(())
    }

    fn Esys_TestParms(c, a: u32, b: u32, d: u32, parms: Void) {
        if [a, b, d] != [ESYS_TR_NONE; 3] {
            unsupported("a session for TestParms");
        }
        // Ours are only read as a part of a TPMT_PUBLIC.
        let data = bytes(Tss2_MU_TPMT_PUBLIC_PARMS_Marshal, parms)?;
        let (alg, parms) = data.split_at(2);
        let public = [alg, &TPM2_ALG_SHA256.to_be_bytes(), &[0; 6], parms, &[0; 4]].concat();
        let public = Reader::new(&public).get::<TpmtPublic>()?;
        c.esys().test_parms(&public.parameters)
    }

    // The nonce is always our own, which nobody can tell from the outside.
    fn Esys_StartAuthSession(c, key: u32, bind: u32, a: u32, b: u32, d: u32, _nonce: Void, kind: u8, symmetric: Void, hash: u16, out: *mut u32) {
        let (key, bind) = (c.optional(key)?, c.optional(bind)?);
        let symmetric = read(Tss2_MU_TPMT_SYM_DEF_Marshal, symmetric)?;
        let tr = c.esys().start_auth_session(key.as_deref(), bind.as_deref(), s!(c, a, b, d), kind, symmetric, hash)?;
        put(out, c.add(tr));
        Ok(())
    }

    fn Esys_FlushContext(c, id: u32) {
        let tr = c.tr(id)?;
        c.esys().flush_context(&tr)?;
        c.objects.remove(&id);
        Ok(())
    }

    fn Esys_CreatePrimary(c, primary: u32, a: u32, b: u32, d: u32, sensitive: Void, public: Void, outside_info: Void, creation_pcr: Void,
            object: *mut u32, out_public: Out, data: Out, hash: Out, ticket: Out) {
        no_creation_data(outside_info, creation_pcr);
        let (sensitive, public) = (sensitive_create(sensitive)?, read_2b(Tss2_MU_TPM2B_PUBLIC_Marshal, public)?);
        let primary = c.tr(primary)?;
        let (tr, public) = c.esys().create_primary(&primary, s!(c, a, b, d), &sensitive, &public)?;
        put(object, c.add(tr));
        [data, hash, ticket].into_iter().for_each(|out| unsafe { put(out, null_mut()) });
        put_public(out_public, &public)
    }

    fn Esys_Create(c, parent: u32, a: u32, b: u32, d: u32, sensitive: Void, public: Void, outside_info: Void, creation_pcr: Void,
            private: Out, out_public: Out, data: Out, hash: Out, ticket: Out) {
        no_creation_data(outside_info, creation_pcr);
        let (sensitive, public) = (sensitive_create(sensitive)?, read_2b(Tss2_MU_TPM2B_PUBLIC_Marshal, public)?);
        let parent = c.tr(parent)?;
        let (p, public) = c.esys().create(&parent, s!(c, a, b, d), &sensitive, &public)?;
        put_plain(private, &p);
        [data, hash, ticket].into_iter().for_each(|out| unsafe { put(out, null_mut()) });
        put_public(out_public, &public)
    }

    fn Esys_Load(c, parent: u32, a: u32, b: u32, d: u32, private: Void, public: Void, object: *mut u32) {
        let parent = c.tr(parent)?;
        let public = read_2b(Tss2_MU_TPM2B_PUBLIC_Marshal, public)?;
        let tr = c.esys().load(&parent, s!(c, a, b, d), &plain(private), &public)?;
        put(object, c.add(tr));
        Ok(())
    }

    fn Esys_LoadExternal(c, a: u32, b: u32, d: u32, private: Void, public: Void, hierarchy: u32, object: *mut u32) {
        let public = read_2b(Tss2_MU_TPM2B_PUBLIC_Marshal, public)?;
        let data = if private.is_null() { Vec::new() } else { bytes(Tss2_MU_TPM2B_SENSITIVE_Marshal, private)? };
        let mut r = Reader::new(&data);
        let sensitive = if data.is_empty() || r.u16()? == 0 {
            None
        } else {
            Some(TpmtSensitive {
                sensitive_type: r.u16()?,
                auth_value: r.tpm2b(TPM2B_AUTH_MAX)?.into(),
                seed_value: r.tpm2b(TPM2B_DIGEST_MAX)?.into(),
                sensitive: r.tpm2b(TPM2B_PRIVATE_KEY_RSA_MAX)?.into(),
            })
        };
        // Older programs pass the handle of the TPM.
        let hierarchy = if hierarchy >= 0x4000_0000 { hierarchy } else { c.tr(hierarchy)?.handle() };
        let tr = c.esys().load_external(s!(c, a, b, d), sensitive.as_ref(), &public, hierarchy)?;
        put(object, c.add(tr));
        Ok(())
    }

    fn Esys_Import(c, parent: u32, a: u32, b: u32, d: u32, key: Void, public: Void, duplicate: Void, seed: Void, symmetric: Void, out: Out) {
        let parent = c.tr(parent)?;
        let public = read_2b(Tss2_MU_TPM2B_PUBLIC_Marshal, public)?;
        let symmetric = read(Tss2_MU_TPMT_SYM_DEF_OBJECT_Marshal, symmetric)?;
        let private = c.esys().import(&parent, s!(c, a, b, d), &plain(key), &public, &plain(duplicate), &plain(seed), &symmetric)?;
        put_plain(out, &private);
        Ok(())
    }

    fn Esys_ReadPublic(c, object: u32, a: u32, b: u32, d: u32, public: Out, name: Out, qualified: Out) {
        let object = c.tr(object)?;
        let (p, n, q) = c.esys().read_public(&object, s!(c, a, b, d))?;
        put_plain(name, &n);
        put_plain(qualified, &q);
        put_public(public, &p)
    }

    fn Esys_Unseal(c, item: u32, a: u32, b: u32, d: u32, out: Out) {
        let item = c.tr(item)?;
        let data = c.esys().unseal(&item, s!(c, a, b, d))?;
        put_plain(out, &data);
        Ok(())
    }

    // An object that is evicted is gone, and there is no new one.
    fn Esys_EvictControl(c, auth: u32, object: u32, a: u32, b: u32, d: u32, persistent: u32, out: *mut u32) {
        let (auth, tr) = (c.tr(auth)?, c.tr(object)?);
        let new = c.esys().evict_control(&auth, &tr, s!(c, a, b, d), persistent)?;
        if tr.handle() == persistent {
            c.objects.remove(&object);
            put(out, ESYS_TR_NONE);
        } else {
            put(out, c.add(new));
        }
        Ok(())
    }

    fn Esys_ContextSave(c, handle: u32, out: Out) {
        let tr = c.tr(handle)?;
        let context = if tr.session_attributes().is_some() {
            let data = c.directly(TPM2_CC_ContextSave, &tr.handle().to_be_bytes())?;
            c.objects.remove(&handle);
            c.saved.insert(tr.handle(), tr);
            data
        } else {
            c.esys().context_save(&tr)?.to_bytes()
        };
        put_structure(out, Tss2_MU_TPMS_CONTEXT_Unmarshal, &context)
    }

    fn Esys_ContextLoad(c, context: Void, out: *mut u32) {
        let context: TpmsContext = read(Tss2_MU_TPMS_CONTEXT_Marshal, context)?;
        let id = if let Some(session) = c.saved.remove(&context.saved_handle) {
            c.directly(TPM2_CC_ContextLoad, &context.to_bytes())?;
            c.add(session)
        } else {
            let tr = c.esys().context_load(&context)?;
            c.add(tr)
        };
        put(out, id);
        Ok(())
    }

    fn Esys_PCR_Read(c, a: u32, b: u32, d: u32, selection: Void, counter: *mut u32, out: Out, values: Out) {
        if [a, b, d] != [ESYS_TR_NONE; 3] {
            unsupported("a session for PCR_Read");
        }
        let (n, selection, digests) = c.esys().pcr_read(&read(Tss2_MU_TPML_PCR_SELECTION_Marshal, selection)?)?;
        put(counter, n);
        put_structure(out, Tss2_MU_TPML_PCR_SELECTION_Unmarshal, &selection.to_bytes())?;
        let mut data = Vec::new();
        put_digest_list(&mut data, &digests);
        put_structure(values, Tss2_MU_TPML_DIGEST_Unmarshal, &data)
    }

    fn Esys_PCR_Extend(c, pcr: u32, a: u32, b: u32, d: u32, digests: Void) {
        let data = bytes(Tss2_MU_TPML_DIGEST_VALUES_Marshal, digests)?;
        let digests = Reader::new(&data).tpml(TPM2_NUM_PCR_BANKS, |r| r.get::<TpmtHa>())?;
        c.esys().pcr_extend(pcr, s!(c, a, b, d), &digests)
    }

    fn Esys_PolicyAuthValue(c, session: u32, a: u32, b: u32, d: u32) {
        let session = c.tr(session)?;
        c.esys().policy_auth_value(&session, s!(c, a, b, d))
    }

    fn Esys_PolicyNvWritten(c, session: u32, a: u32, b: u32, d: u32, written: u8) {
        let session = c.tr(session)?;
        c.esys().policy_nv_written(&session, s!(c, a, b, d), written != 0)
    }

    fn Esys_PolicyAuthorizeNV(c, auth: u32, index: u32, session: u32, a: u32, b: u32, d: u32) {
        let (auth, index, session) = (c.tr(auth)?, c.tr(index)?, c.tr(session)?);
        c.esys().policy_authorize_nv(&auth, &index, &session, s!(c, a, b, d))
    }

    fn Esys_PolicyPCR(c, session: u32, a: u32, b: u32, d: u32, digest: Void, pcrs: Void) {
        let session = c.tr(session)?;
        let pcrs = read(Tss2_MU_TPML_PCR_SELECTION_Marshal, pcrs)?;
        c.esys().policy_pcr(&session, s!(c, a, b, d), &plain(digest), &pcrs)
    }

    fn Esys_PolicyOR(c, session: u32, a: u32, b: u32, d: u32, digests: Void) {
        let session = c.tr(session)?;
        let data = bytes(Tss2_MU_TPML_DIGEST_Marshal, digests)?;
        let digests = Reader::new(&data).tpml(TPML_DIGEST_MAX, |r| r.tpm2b(TPM2B_DIGEST_MAX))?;
        c.esys().policy_or(&session, s!(c, a, b, d), &digests)
    }

    fn Esys_PolicyGetDigest(c, session: u32, a: u32, b: u32, d: u32, out: Out) {
        let session = c.tr(session)?;
        let digest = c.esys().policy_get_digest(&session, s!(c, a, b, d))?;
        put_plain(out, &digest);
        Ok(())
    }

    fn Esys_PolicyAuthorize(c, session: u32, a: u32, b: u32, d: u32, approved: Void, reference: Void, key: Void, ticket: Void) {
        let session = c.tr(session)?;
        let ticket = read(Tss2_MU_TPMT_TK_VERIFIED_Marshal, ticket)?;
        c.esys().policy_authorize(&session, s!(c, a, b, d), &plain(approved), &plain(reference), &plain(key), &ticket)
    }

    fn Esys_PolicySigned(c, object: u32, session: u32, a: u32, b: u32, d: u32, nonce: Void, cp_hash: Void, reference: Void, expiration: i32,
            auth: Void, timeout: Out, ticket: Out) {
        let (object, session) = (c.tr(object)?, c.tr(session)?);
        let auth = read(Tss2_MU_TPMT_SIGNATURE_Marshal, auth)?;
        c.esys().policy_signed(&object, &session, s!(c, a, b, d), &plain(nonce), &plain(cp_hash), &plain(reference), expiration, &auth)?;
        put(timeout, null_mut());
        put(ticket, null_mut());
        Ok(())
    }

    fn Esys_PolicySecret(c, auth: u32, session: u32, a: u32, b: u32, d: u32, nonce: Void, cp_hash: Void, reference: Void, expiration: i32,
            timeout: Out, ticket: Out) {
        let (auth, session) = (c.tr(auth)?, c.tr(session)?);
        c.esys().policy_secret(&auth, &session, s!(c, a, b, d), &plain(nonce), &plain(cp_hash), &plain(reference), expiration)?;
        put(timeout, null_mut());
        put(ticket, null_mut());
        Ok(())
    }

    fn Esys_VerifySignature(c, key: u32, a: u32, b: u32, d: u32, digest: Void, signature: Void, out: Out) {
        let key = c.tr(key)?;
        let signature = read(Tss2_MU_TPMT_SIGNATURE_Marshal, signature)?;
        let ticket = c.esys().verify_signature(&key, s!(c, a, b, d), &plain(digest), &signature)?;
        put_structure(out, Tss2_MU_TPMT_TK_VERIFIED_Unmarshal, &ticket.to_bytes())
    }

    fn Esys_NV_DefineSpace(c, auth_handle: u32, a: u32, b: u32, d: u32, auth: Void, public: Void, index: *mut u32) {
        let auth_handle = c.tr(auth_handle)?;
        let public = read_2b(Tss2_MU_TPM2B_NV_PUBLIC_Marshal, public)?;
        let tr = c.esys().nv_define_space(&auth_handle, s!(c, a, b, d), &plain(auth), &public)?;
        put(index, c.add(tr));
        Ok(())
    }

    fn Esys_NV_UndefineSpace(c, auth: u32, index: u32, a: u32, b: u32, d: u32) {
        let (auth, tr) = (c.tr(auth)?, c.tr(index)?);
        c.esys().nv_undefine_space(&auth, &tr, s!(c, a, b, d))?;
        c.objects.remove(&index);
        Ok(())
    }

    fn Esys_NV_ReadPublic(c, index: u32, a: u32, b: u32, d: u32, public: Out, name: Out) {
        let index = c.tr(index)?;
        let (p, n) = c.esys().nv_read_public(&index, s!(c, a, b, d))?;
        put_plain(name, &n);
        put_structure(public, Tss2_MU_TPM2B_NV_PUBLIC_Unmarshal, &marshal_2b(&p))
    }

    fn Esys_NV_Write(c, auth: u32, index: u32, a: u32, b: u32, d: u32, data: Void, offset: u16) {
        let (auth, index) = (c.tr(auth)?, c.tr(index)?);
        c.esys().nv_write(&auth, &index, s!(c, a, b, d), &plain(data), offset)
    }

    fn Esys_NV_Extend(c, auth: u32, index: u32, a: u32, b: u32, d: u32, data: Void) {
        let (auth, index) = (c.tr(auth)?, c.tr(index)?);
        c.esys().nv_extend(&auth, &index, s!(c, a, b, d), &plain(data))
    }

    fn Esys_NV_Read(c, auth: u32, index: u32, a: u32, b: u32, d: u32, size: u16, offset: u16, out: Out) {
        let (auth, index) = (c.tr(auth)?, c.tr(index)?);
        let data = c.esys().nv_read(&auth, &index, s!(c, a, b, d), size, offset)?;
        put_plain(out, &data);
        Ok(())
    }

    fn Esys_NV_Certify(c, sign: u32, auth: u32, index: u32, a: u32, b: u32, d: u32, data: Void, scheme: Void, size: u16, offset: u16,
            attest: Out, signature: Out) {
        let (sign, auth, index) = (c.tr(sign)?, c.tr(auth)?, c.tr(index)?);
        let scheme = read(Tss2_MU_TPMT_SIG_SCHEME_Marshal, scheme)?;
        let result = c.esys().nv_certify(&sign, &auth, &index, s!(c, a, b, d), &plain(data), &scheme, size, offset)?;
        put_attestation(attest, signature, result)
    }

    fn Esys_Quote(c, sign: u32, a: u32, b: u32, d: u32, data: Void, scheme: Void, pcrs: Void, attest: Out, signature: Out) {
        let sign = c.tr(sign)?;
        let scheme = read(Tss2_MU_TPMT_SIG_SCHEME_Marshal, scheme)?;
        let pcrs = read(Tss2_MU_TPML_PCR_SELECTION_Marshal, pcrs)?;
        let result = c.esys().quote(&sign, s!(c, a, b, d), &plain(data), &scheme, &pcrs)?;
        put_attestation(attest, signature, result)
    }

    fn Esys_GetSessionAuditDigest(c, admin: u32, sign: u32, session: u32, a: u32, b: u32, d: u32, data: Void, scheme: Void,
            attest: Out, signature: Out) {
        let (admin, sign, session) = (c.tr(admin)?, c.tr(sign)?, c.tr(session)?);
        let scheme = read(Tss2_MU_TPMT_SIG_SCHEME_Marshal, scheme)?;
        let result = c.esys().get_session_audit_digest(&admin, &sign, &session, s!(c, a, b, d), &plain(data), &scheme)?;
        put_attestation(attest, signature, result)
    }

    fn Esys_TR_SetAuth(c, id: u32, auth: Void) {
        c.tr(id)?.set_auth(&plain(auth));
        Ok(())
    }

    fn Esys_TR_GetName(c, id: u32, name: Out) {
        put_plain(name, &c.tr(id)?.name());
        Ok(())
    }

    fn Esys_TR_GetTpmHandle(c, id: u32, handle: *mut u32) {
        put(handle, c.tr(id)?.handle());
        Ok(())
    }

    fn Esys_TR_Close(c, id: *mut u32) {
        match c.uses.get_mut(&*id) {
            Some(n) if *n > 1 => *n -= 1,
            _ => {
                c.objects.remove(&*id).ok_or(Tss2Rc::ESYS_BAD_TR)?;
                c.uses.remove(&*id);
                id.write(ESYS_TR_NONE);
            }
        }
        Ok(())
    }

    fn Esys_TR_Serialize(c, id: u32, out: *mut *mut u8, size: *mut usize) {
        let data = c.tr(id)?.serialize()?;
        let p = allocate().cast::<u8>();
        data.as_ptr().copy_to(p, data.len());
        put(out, p);
        put(size, data.len());
        Ok(())
    }

    fn Esys_TR_Deserialize(c, data: *const u8, size: usize, out: *mut u32) {
        let tr = Tr::deserialize(std::slice::from_raw_parts(data, size))?;
        put(out, c.add(tr));
        Ok(())
    }

    fn Esys_TR_FromTPMPublic(c, handle: u32, a: u32, b: u32, d: u32, out: *mut u32) {
        let tr = c.esys().tr_from_tpm_public(handle, s!(c, a, b, d))?;
        let id = c.uses.keys().copied().find(|id| c.objects.get(id).is_some_and(|o| o.handle() == handle));
        let id = id.unwrap_or_else(|| c.add(tr));
        *c.uses.entry(id).or_default() += 1;
        put(out, id);
        Ok(())
    }

    fn Esys_TRSess_GetAttributes(c, id: u32, flags: *mut u8) {
        put(flags, c.tr(id)?.session_attributes().ok_or(Tss2Rc::ESYS_BAD_TR)?);
        Ok(())
    }

    fn Esys_TRSess_SetAttributes(c, id: u32, flags: u8, mask: u8) {
        c.tr(id)?.set_session_attributes(flags, mask)
    }

    fn Esys_TRSess_GetNonceTPM(c, id: u32, out: Out) {
        put_plain(out, &c.tr(id)?.session_nonce_tpm().ok_or(Tss2Rc::ESYS_BAD_TR)?);
        Ok(())
    }
}
