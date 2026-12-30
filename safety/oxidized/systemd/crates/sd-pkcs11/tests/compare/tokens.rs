//! All functions on a token of SoftHSM: with the module configured as such, with `p11-kit remote`, and with systemd-driver-host in the place of that
//! program, each by libp11-kit and by ours. It is the token of the test image, see upstream/fixtures.nix: `$SOFTHSM_TOKENS` is its directory,
//! `$SOFTHSM_MODULE` the module, `$P11KIT_PROGRAM` p11-kit and `$SYSTEMD_DRIVER_HOST_PATH` the host.

use std::fmt::Debug;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr::null_mut;

use sd_pkcs11::capi::*;
use sd_pkcs11::{Attribute, Directories, Error, Mechanism, Modules, Session, Uri};

use crate::library::{CModule, CModules};
use crate::random::one_at_a_time;

const ATTRIBUTES: &[CK_ULONG] = &[
    CKA_CLASS,
    CKA_TOKEN,
    CKA_LABEL,
    CKA_VALUE,
    CKA_CERTIFICATE_TYPE,
    CKA_KEY_TYPE,
    CKA_ID,
    CKA_SENSITIVE,
    CKA_DECRYPT,
    CKA_DERIVE,
    CKA_MODULUS,
    CKA_PUBLIC_EXPONENT,
    CKA_PUBLIC_KEY_INFO,
    CKA_EXTRACTABLE,
    CKA_EC_PARAMS,
    CKA_EC_POINT,
    0x8000_1234,
];

/// The functions of a session, by either implementation. Errors are the numbers of PKCS#11.
trait Token {
    fn login(&self, pin: Option<&[u8]>) -> Result<(), CK_RV>;
    fn find(&self, attributes: &[Attribute]) -> Result<Vec<CK_OBJECT_HANDLE>, CK_RV>;
    fn attribute(
        &self,
        object: CK_OBJECT_HANDLE,
        kind: CK_ULONG,
        room: usize,
    ) -> (Result<(), CK_RV>, CK_ULONG, Vec<u8>);
    fn sizes(&self, object: CK_OBJECT_HANDLE) -> (Result<(), CK_RV>, Vec<CK_ULONG>);
    fn decrypt(
        &self,
        m: &Mechanism<'_>,
        key: CK_OBJECT_HANDLE,
        data: &[u8],
    ) -> Result<Vec<u8>, CK_RV>;
    fn derive(
        &self,
        m: &Mechanism<'_>,
        key: CK_OBJECT_HANDLE,
        template: &[Attribute],
    ) -> Result<CK_OBJECT_HANDLE, CK_RV>;
    fn destroy(&self, object: CK_OBJECT_HANDLE) -> Result<(), CK_RV>;
    fn random(&self, n: usize) -> Result<Vec<u8>, CK_RV>;
    fn info(&self) -> Result<CK_SESSION_INFO, CK_RV>;
}

struct CSession<'a> {
    module: &'a CModule<'a>,
    session: CK_SESSION_HANDLE,
}

fn check(rv: CK_RV) -> Result<(), CK_RV> {
    if rv == 0 { Ok(()) } else { Err(rv) }
}

fn c_attribute(a: &Attribute) -> CK_ATTRIBUTE {
    CK_ATTRIBUTE {
        kind: a.kind,
        pValue: a.value.as_ptr().cast_mut().cast(),
        ulValueLen: a.value.len() as CK_ULONG,
    }
}

fn with_mechanism<T>(m: &Mechanism<'_>, f: impl FnOnce(*mut CK_MECHANISM) -> T) -> T {
    let mut oaep = CK_RSA_PKCS_OAEP_PARAMS {
        hashAlg: 0,
        mgf: 0,
        source: CKZ_DATA_SPECIFIED,
        pSourceData: null_mut(),
        ulSourceDataLen: 0,
    };
    let mut ecdh = CK_ECDH1_DERIVE_PARAMS {
        kdf: CKD_NULL,
        ulSharedDataLen: 0,
        pSharedData: null_mut(),
        ulPublicDataLen: 0,
        pPublicData: null_mut(),
    };
    let (mechanism, parameter, size) = match *m {
        Mechanism::RsaPkcs => (CKM_RSA_PKCS, null_mut(), 0),
        Mechanism::RsaPkcsOaep { hash, mgf } => {
            (oaep.hashAlg, oaep.mgf) = (hash, mgf);
            (
                CKM_RSA_PKCS_OAEP,
                (&raw mut oaep).cast(),
                size_of_val(&oaep),
            )
        }
        Mechanism::Ecdh1Derive { public_data } => {
            ecdh.ulPublicDataLen = public_data.len() as CK_ULONG;
            ecdh.pPublicData = public_data.as_ptr().cast_mut();
            (CKM_ECDH1_DERIVE, (&raw mut ecdh).cast(), size_of_val(&ecdh))
        }
    };
    let mut m = CK_MECHANISM {
        mechanism,
        pParameter: parameter,
        ulParameterLen: size as CK_ULONG,
    };
    f(&raw mut m)
}

/// Calls a function of the module that p11-kit has checked to be there.
macro_rules! call {
    ($self:ident, $function:ident, $($argument:expr),*) => {
        // SAFETY: all pointers are to variables, or to buffers whose size comes with them.
        check(unsafe { ($self.module.functions().$function.unwrap())($self.session, $($argument),*) })
    };
}

impl Token for CSession<'_> {
    fn login(&self, pin: Option<&[u8]>) -> Result<(), CK_RV> {
        let (p, n) = pin.map_or((null_mut(), 0), |p| (p.as_ptr().cast_mut(), p.len()));
        call!(self, C_Login, CKU_USER, p, n as CK_ULONG)
    }

    fn find(&self, attributes: &[Attribute]) -> Result<Vec<CK_OBJECT_HANDLE>, CK_RV> {
        let mut a: Vec<_> = attributes.iter().map(c_attribute).collect();
        call!(self, C_FindObjectsInit, a.as_mut_ptr(), a.len() as CK_ULONG)?;
        let mut objects = Vec::new();
        loop {
            let (mut object, mut n) = (0, 0);
            call!(self, C_FindObjects, &raw mut object, 1, &raw mut n)?;
            if n == 0 {
                break;
            }
            objects.push(object);
        }
        // SAFETY: the session is valid.
        check(unsafe { (self.module.functions().C_FindObjectsFinal.unwrap())(self.session) })?;
        Ok(objects)
    }

    fn attribute(
        &self,
        object: CK_OBJECT_HANDLE,
        kind: CK_ULONG,
        room: usize,
    ) -> (Result<(), CK_RV>, CK_ULONG, Vec<u8>) {
        let mut buffer = vec![0; room];
        let mut a = CK_ATTRIBUTE {
            kind,
            pValue: buffer.as_mut_ptr().cast(),
            ulValueLen: room as CK_ULONG,
        };
        let r = call!(self, C_GetAttributeValue, object, &raw mut a, 1);
        (r, a.ulValueLen, buffer)
    }

    fn sizes(&self, object: CK_OBJECT_HANDLE) -> (Result<(), CK_RV>, Vec<CK_ULONG>) {
        let mut a: Vec<_> = ATTRIBUTES
            .iter()
            .map(|kind| CK_ATTRIBUTE {
                kind: *kind,
                pValue: null_mut(),
                ulValueLen: 0,
            })
            .collect();
        let r = call!(
            self,
            C_GetAttributeValue,
            object,
            a.as_mut_ptr(),
            a.len() as CK_ULONG
        );
        (r, a.iter().map(|a| a.ulValueLen).collect())
    }

    fn decrypt(
        &self,
        m: &Mechanism<'_>,
        key: CK_OBJECT_HANDLE,
        data: &[u8],
    ) -> Result<Vec<u8>, CK_RV> {
        with_mechanism(m, |m| call!(self, C_DecryptInit, m, key))?;
        // As upstream's pkcs11-util.c does it: a second time if the module wants more room.
        let mut n = data.len() as CK_ULONG;
        let mut run = || {
            let mut out = vec![0; n as usize];
            let (p, size) = (data.as_ptr().cast_mut(), data.len() as CK_ULONG);
            call!(self, C_Decrypt, p, size, out.as_mut_ptr(), &raw mut n)?;
            out.truncate(n as usize);
            Ok(out)
        };
        match run() {
            Err(CKR_BUFFER_TOO_SMALL) => run(),
            r => r,
        }
    }

    fn derive(
        &self,
        m: &Mechanism<'_>,
        key: CK_OBJECT_HANDLE,
        template: &[Attribute],
    ) -> Result<CK_OBJECT_HANDLE, CK_RV> {
        let mut t: Vec<_> = template.iter().map(c_attribute).collect();
        let mut derived = 0;
        with_mechanism(m, |m| {
            call!(
                self,
                C_DeriveKey,
                m,
                key,
                t.as_mut_ptr(),
                t.len() as CK_ULONG,
                &raw mut derived
            )
        })?;
        Ok(derived)
    }

    fn destroy(&self, object: CK_OBJECT_HANDLE) -> Result<(), CK_RV> {
        call!(self, C_DestroyObject, object)
    }

    fn random(&self, n: usize) -> Result<Vec<u8>, CK_RV> {
        let mut out = vec![0; n];
        call!(self, C_GenerateRandom, out.as_mut_ptr(), n as CK_ULONG)?;
        Ok(out)
    }

    fn info(&self) -> Result<CK_SESSION_INFO, CK_RV> {
        // SAFETY: the structure is plain data.
        let mut info = unsafe { std::mem::zeroed() };
        call!(self, C_GetSessionInfo, &raw mut info)?;
        Ok(info)
    }
}

fn number<T>(r: sd_pkcs11::Result<T>) -> Result<T, CK_RV> {
    r.map_err(|e| e.0)
}

impl Token for Session<'_> {
    fn login(&self, pin: Option<&[u8]>) -> Result<(), CK_RV> {
        number(self.login(pin))
    }

    fn find(&self, attributes: &[Attribute]) -> Result<Vec<CK_OBJECT_HANDLE>, CK_RV> {
        let mut objects = Vec::new();
        self.find(attributes, |o| {
            objects.push(o);
            Ok::<_, ()>(true)
        })
        .unwrap();
        Ok(objects)
    }

    fn attribute(
        &self,
        object: CK_OBJECT_HANDLE,
        kind: CK_ULONG,
        room: usize,
    ) -> (Result<(), CK_RV>, CK_ULONG, Vec<u8>) {
        let mut buffer = vec![0; room];
        let (r, [size]) = self.attribute_values(object, [(kind, Some(&mut buffer))]);
        (number(r), size, buffer)
    }

    fn sizes(&self, object: CK_OBJECT_HANDLE) -> (Result<(), CK_RV>, Vec<CK_ULONG>) {
        let mut kinds = ATTRIBUTES.iter();
        let wanted: [_; 17] = std::array::from_fn(|_| (*kinds.next().unwrap(), None));
        assert!(kinds.next().is_none());
        let (r, sizes) = self.attribute_values(object, wanted);
        (number(r), sizes.to_vec())
    }

    fn decrypt(
        &self,
        m: &Mechanism<'_>,
        key: CK_OBJECT_HANDLE,
        data: &[u8],
    ) -> Result<Vec<u8>, CK_RV> {
        number(self.decrypt_init(m, key))?;
        number(self.decrypt(data)).map(|e| e.to_vec())
    }

    fn derive(
        &self,
        m: &Mechanism<'_>,
        key: CK_OBJECT_HANDLE,
        template: &[Attribute],
    ) -> Result<CK_OBJECT_HANDLE, CK_RV> {
        number(self.derive_key(m, key, template))
    }

    fn destroy(&self, object: CK_OBJECT_HANDLE) -> Result<(), CK_RV> {
        number(self.destroy_object(object))
    }

    fn random(&self, n: usize) -> Result<Vec<u8>, CK_RV> {
        let mut out = vec![0; n];
        number(self.random(&mut out)).map(|()| out)
    }

    fn info(&self) -> Result<CK_SESSION_INFO, CK_RV> {
        number(self.info())
    }
}

/// What everything returned, one call after the other
struct Log(Vec<String>);

impl Log {
    fn add(&mut self, what: &str, result: impl Debug) {
        self.0.push(format!("{what}: {result:02x?}"));
    }
}

/// With the public key of a certificate, which is not something that modules of others are needed for.
fn encrypt(directory: &Path, certificate: &[u8], options: &[&str], data: &[u8]) -> Vec<u8> {
    let [file, key] = ["certificate.der", "key.pem"].map(|f| directory.join(f));
    fs::write(&file, certificate).unwrap();
    let status = Command::new("openssl")
        .args(["x509", "-inform", "DER", "-pubkey", "-noout", "-in"])
        .args([&file, Path::new("-out"), &key])
        .status()
        .unwrap();
    assert!(status.success());
    let mut child = Command::new("openssl")
        .args(["pkeyutl", "-encrypt", "-pubin", "-inkey"])
        .arg(key)
        .args(options)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(data).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    output.stdout
}

fn use_token(token: &dyn Token, log: &mut Log, directory: &Path, encrypted: &mut Vec<Vec<u8>>) {
    let label = |l: &str, class| {
        [
            Attribute::new(CKA_LABEL, l.as_bytes()),
            Attribute::ulong(CKA_CLASS, class),
        ]
    };
    // Without a PIN there are only the public objects.
    let public = token.find(&[]).unwrap();
    log.add("public objects", public.len());
    log.add("no PIN", token.login(None));
    log.add("wrong PIN", token.login(Some(b"4321")));
    log.add("PIN", token.login(Some(b"1234")));
    log.add("again", token.login(Some(b"1234")));
    log.add("session", token.info());

    // SoftHSM numbers objects as they are found, so they are sorted by what is in them.
    let mut objects = Vec::new();
    for object in token.find(&[]).unwrap() {
        let mut values = Vec::new();
        let sizes = token.sizes(object);
        for (kind, size) in ATTRIBUTES.iter().zip(&sizes.1) {
            if *size == CK_UNAVAILABLE_INFORMATION {
                values.push((Err(0), token.attribute(object, *kind, 100)));
                continue;
            }
            let n = *size as usize;
            values.push((Ok(*kind), token.attribute(object, *kind, n)));
            values.push((Ok(*kind), token.attribute(object, *kind, n + 9)));
            // The protocol cannot tell a buffer without room from none.
            if n > 1 {
                values.push((Ok(*kind), token.attribute(object, *kind, n - 1)));
            }
        }
        objects.push(format!("{sizes:?} {values:02x?}"));
    }
    objects.sort();
    log.0.append(&mut objects);
    log.add("no object", token.sizes(12345).0);

    let value = |object, kind| {
        let (r, n, _) = token.attribute(object, kind, 10000);
        r.unwrap();
        token.attribute(object, kind, n as usize).2
    };
    let one = |l: &str, class| {
        let found = token.find(&label(l, class)).unwrap();
        assert_eq!(found.len(), 1, "{l} {class}");
        found[0]
    };
    let certificate = value(one("RSATestKey", CKO_CERTIFICATE), CKA_VALUE);
    let key = one("RSATestKey", CKO_PRIVATE_KEY);
    let oaep = ["-pkeyopt", "rsa_padding_mode:oaep"];
    let mechanisms = [
        (Mechanism::RsaPkcs, vec![]),
        (
            Mechanism::RsaPkcsOaep {
                hash: CKM_SHA_1,
                mgf: CKG_MGF1_SHA1,
            },
            oaep.to_vec(),
        ),
        (
            Mechanism::RsaPkcsOaep {
                hash: CKM_SHA256,
                mgf: CKG_MGF1_SHA256,
            },
            [&oaep[..], &["-pkeyopt", "rsa_oaep_md:sha256"]].concat(),
        ),
    ];
    for (i, (m, options)) in mechanisms.iter().enumerate() {
        // The same data for all of them, as encryption has random numbers in it
        if encrypted.len() <= i {
            encrypted.push(encrypt(directory, &certificate, options, b"a secret"));
        }
        for data in [&encrypted[i][..], &[1; 256], &[1], &[]] {
            // The last one is not for C, whose buffer would have no size.
            if !data.is_empty() {
                log.add(&format!("decrypt {m:?}"), token.decrypt(m, key, data));
            }
        }
    }

    let ec = one("ECTestKey", CKO_PRIVATE_KEY);
    let point = value(one("ECTestKey", CKO_PUBLIC_KEY), CKA_EC_POINT);
    let template = [
        Attribute::new(CKA_TOKEN, &[0]),
        Attribute::ulong(CKA_CLASS, CKO_SECRET_KEY),
        Attribute::ulong(CKA_KEY_TYPE, CKK_GENERIC_SECRET),
        Attribute::new(CKA_SENSITIVE, &[0]),
        Attribute::new(CKA_EXTRACTABLE, &[1]),
    ];
    for public_data in [&point[2..], &point, &[4; 65], &[]] {
        let derived = token.derive(&Mechanism::Ecdh1Derive { public_data }, ec, &template);
        log.add(
            "derive",
            derived.map(|o| (value(o, CKA_VALUE), token.destroy(o), token.sizes(o).0)),
        );
    }
    log.add(
        "wrong key",
        token
            .derive(
                &Mechanism::Ecdh1Derive {
                    public_data: &point,
                },
                key,
                &template,
            )
            .err(),
    );
    let random = token.random(1000).unwrap();
    assert!(random.iter().any(|b| *b != 0));
}

struct Setup {
    root: PathBuf,
}

fn variable(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("${name} is not set"))
}

impl Setup {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("sd-pkcs11-tokens-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let configuration = root.join("softhsm2.conf");
        let tokens = root.join("tokens");
        fs::write(
            &configuration,
            format!(
                "directories.tokendir = {}\nobjectstore.backend = file\n",
                tokens.display()
            ),
        )
        .unwrap();
        // SAFETY: no other test runs at the same time.
        unsafe { std::env::set_var("SOFTHSM2_CONF", configuration) };
        let module = variable("SOFTHSM_MODULE");
        for (name, settings) in [
            ("local", format!("module: {module}\n")),
            (
                "remote",
                format!("remote: |{} remote {module}\n", variable("P11KIT_PROGRAM")),
            ),
            (
                "host",
                format!(
                    "remote: |{} pkcs11 {module}\n",
                    variable("SYSTEMD_DRIVER_HOST_PATH")
                ),
            ),
        ] {
            fs::create_dir_all(root.join(name)).unwrap();
            fs::write(root.join(name).join("softhsm.module"), settings).unwrap();
        }
        Self { root }
    }

    /// SoftHSM writes into the directory that there was a wrong PIN, so each run gets it as it was.
    fn reset_tokens(&self) {
        let tokens = self.root.join("tokens");
        let _ = fs::remove_dir_all(&tokens);
        for token in fs::read_dir(variable("SOFTHSM_TOKENS")).unwrap() {
            let token = token.unwrap();
            let to = tokens.join(token.file_name());
            fs::create_dir_all(&to).unwrap();
            for file in fs::read_dir(token.path()).unwrap() {
                let file = file.unwrap();
                fs::write(to.join(file.file_name()), fs::read(file.path()).unwrap()).unwrap();
            }
        }
    }

    fn directories(&self, name: &str) -> Directories {
        Directories {
            system: self.root.join("none"),
            user: self.root.join("none"),
            package_modules: self.root.join(name),
            libraries: vec![],
        }
    }
}

#[test]
#[ignore = "needs libp11-kit and SoftHSM"]
fn tokens() {
    let _guard = one_at_a_time();
    let setup = Setup::new();
    let mut encrypted = Vec::new();
    let mut logs = Vec::new();
    for name in ["local", "remote", "host"] {
        let d = setup.directories(name);

        setup.reset_tokens();
        let mut log = Log(Vec::new());
        let modules = CModules::load(&d).unwrap();
        let m = &modules.modules()[0];
        let slots = m.slots().unwrap();
        log.add("slots", &slots);
        for slot in &slots {
            log.add("slot", c_infos(m, *slot));
        }
        log.add("no slot", (c_infos(m, 999), m.open_session(999).err()));
        let session = m.open_session(slots[0]).unwrap();
        let session = CSession { module: m, session };
        use_token(&session, &mut log, &setup.root, &mut encrypted);
        logs.push(log.0);
        drop(modules);

        setup.reset_tokens();
        let mut log = Log(Vec::new());
        let modules = Modules::load(&d).unwrap();
        let m = &modules.modules()[0];
        let slots = m.slots().unwrap();
        log.add("slots", &slots);
        let infos = |slot| {
            let mechanism = number(m.mechanism_info(slot, CKM_ECDH1_DERIVE));
            (
                number(m.info()),
                number(m.slot_info(slot)),
                number(m.token_info(slot)).map(without_time),
                mechanism,
            )
        };
        for slot in &slots {
            log.add("slot", infos(*slot));
            let uri = Uri::from(&m.token_info(*slot).unwrap()).to_string();
            assert!(uri.starts_with("pkcs11:model=SoftHSM%20v2;"), "{uri}");
        }
        log.add("no slot", (infos(999), number(m.open_session(999)).err()));
        let session = m.open_session(slots[0]).unwrap();
        use_token(&session, &mut log, &setup.root, &mut encrypted);
        logs.push(log.0);
        assert_eq!(session.close(), Ok(()));
        // The number of a session that is closed is that of none.
        let again = m.open_session(slots[0]).unwrap();
        assert_eq!(again.login(Some(b"x")), Err(Error(CKR_PIN_INCORRECT)));
    }
    let first = &logs[0];
    for (log, name) in logs.iter().zip([
        "libp11-kit",
        "ours",
        "libp11-kit, remote",
        "ours, remote",
        "libp11-kit, host",
        "ours, host",
    ]) {
        assert_eq!(log.len(), first.len(), "{name}");
        for (l, f) in log.iter().zip(first) {
            assert_eq!(l, f, "{name}");
        }
    }
    println!(
        "{} results are the same in {} setups",
        first.len(),
        logs.len()
    );
    for l in first
        .iter()
        .filter(|l| l.contains("decrypt") || l.contains("derive"))
    {
        println!("{l}");
    }
    fs::remove_dir_all(setup.root).unwrap();
}

/// SoftHSM says what time it is.
fn without_time(info: CK_TOKEN_INFO) -> CK_TOKEN_INFO {
    CK_TOKEN_INFO {
        utcTime: [0; 16],
        ..info
    }
}

type Infos = (
    Result<CK_INFO, CK_RV>,
    Result<CK_SLOT_INFO, CK_RV>,
    Result<CK_TOKEN_INFO, CK_RV>,
    Result<CK_MECHANISM_INFO, CK_RV>,
);

fn c_infos(m: &CModule<'_>, slot: CK_SLOT_ID) -> Infos {
    fn get<T>(f: impl FnOnce(*mut T) -> CK_RV) -> Result<T, CK_RV> {
        let mut t = std::mem::MaybeUninit::zeroed();
        check(f(t.as_mut_ptr()))?;
        // SAFETY: the structures are plain data.
        Ok(unsafe { t.assume_init() })
    }
    let f = m.functions();
    (
        // SAFETY: there is room for the result.
        get(|i| unsafe { (f.C_GetInfo.unwrap())(i) }),
        // SAFETY: as above.
        get(|i| unsafe { (f.C_GetSlotInfo.unwrap())(slot, i) }),
        // SAFETY: as above.
        get(|i| unsafe { (f.C_GetTokenInfo.unwrap())(slot, i) }).map(without_time),
        // SAFETY: as above.
        get(|i| unsafe { (f.C_GetMechanismInfo.unwrap())(slot, CKM_ECDH1_DERIVE, i) }),
    )
}
