use std::cell::RefCell;
use std::ffi::CStr;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;

use crate::message::{Function, HANDSHAKE, Reader, Writer};
use crate::module::{Calls, Wanted};
use crate::remote::Remote;
use crate::serve::Server;
use crate::*;

/// A module that remembers how it was called, and has an answer to everything.
#[derive(Default)]
struct Fake(RefCell<Vec<String>>);

impl Fake {
    fn log(&self, call: String) {
        self.0.borrow_mut().push(call);
    }
}

const VERSION: CK_VERSION = CK_VERSION { major: 3, minor: 1 };

impl Calls for Fake {
    fn initialize(&self, reserved: Option<&CStr>) -> Result {
        self.log(format!("initialize {reserved:?}"));
        Ok(())
    }
    fn initialize_unmanaged(&self) -> Result {
        self.log("unmanaged".into());
        Ok(())
    }
    fn finalize(&self) -> Result {
        self.log("finalize".into());
        Ok(())
    }
    fn info(&self) -> Result<CK_INFO> {
        Ok(CK_INFO {
            cryptokiVersion: VERSION,
            manufacturerID: [b'm'; 32],
            flags: 5,
            libraryDescription: [0xff; 32],
            libraryVersion: VERSION,
        })
    }
    fn slot_count(&self) -> Result<CK_ULONG> {
        Ok(3)
    }
    fn slots(&self, slots: &mut [CK_SLOT_ID]) -> Result<CK_ULONG> {
        if slots.len() < 3 {
            return Err(Error(CKR_BUFFER_TOO_SMALL));
        }
        slots[..3].copy_from_slice(&[1, 2, CK_ULONG::MAX]);
        // More than there is room for, if it is not more than this
        Ok(if slots.len() == 3 { 1000 } else { 3 })
    }
    fn slot_info(&self, slot: CK_SLOT_ID) -> Result<CK_SLOT_INFO> {
        Ok(CK_SLOT_INFO {
            slotDescription: [slot as u8; 64],
            manufacturerID: [1; 32],
            flags: slot,
            hardwareVersion: VERSION,
            firmwareVersion: VERSION,
        })
    }
    fn token_info(&self, slot: CK_SLOT_ID) -> Result<CK_TOKEN_INFO> {
        if slot == 9 {
            return Err(Error(CKR_TOKEN_NOT_PRESENT));
        }
        Ok(CK_TOKEN_INFO {
            label: [1; 32],
            manufacturerID: [2; 32],
            model: [3; 16],
            serialNumber: [4; 16],
            flags: 1,
            ulMaxSessionCount: 2,
            ulSessionCount: 3,
            ulMaxRwSessionCount: 4,
            ulRwSessionCount: 5,
            ulMaxPinLen: 6,
            ulMinPinLen: 7,
            ulTotalPublicMemory: 8,
            ulFreePublicMemory: 9,
            ulTotalPrivateMemory: 10,
            ulFreePrivateMemory: CK_ULONG::MAX,
            hardwareVersion: VERSION,
            firmwareVersion: VERSION,
            utcTime: [5; 16],
        })
    }
    fn mechanism_info(&self, slot: CK_SLOT_ID, mechanism: CK_ULONG) -> Result<CK_MECHANISM_INFO> {
        Ok(CK_MECHANISM_INFO {
            ulMinKeySize: slot,
            ulMaxKeySize: mechanism,
            flags: 7,
        })
    }
    fn open_session(&self, slot: CK_SLOT_ID, flags: CK_ULONG) -> Result<CK_SESSION_HANDLE> {
        Ok(slot.wrapping_mul(100).wrapping_add(flags))
    }
    fn close_session(&self, session: CK_SESSION_HANDLE) -> Result {
        self.log(format!("close {session}"));
        Ok(())
    }
    fn session_info(&self, session: CK_SESSION_HANDLE) -> Result<CK_SESSION_INFO> {
        Ok(CK_SESSION_INFO {
            slotID: 1,
            state: 2,
            flags: 3,
            ulDeviceError: session,
        })
    }
    fn login(&self, session: CK_SESSION_HANDLE, user: CK_ULONG, pin: Option<&[u8]>) -> Result {
        self.log(format!("login {session} {user} {pin:?}"));
        Ok(())
    }
    fn destroy_object(&self, session: CK_SESSION_HANDLE, object: CK_OBJECT_HANDLE) -> Result {
        self.log(format!("destroy {session} {object}"));
        Ok(())
    }
    /// The object says what size all of its attributes have.
    fn attributes(
        &self,
        _: CK_SESSION_HANDLE,
        object: CK_OBJECT_HANDLE,
        wanted: &mut [Wanted<'_>],
    ) -> (Result, Vec<CK_ULONG>) {
        for (_, buffer) in wanted.iter_mut() {
            if let Some(b) = buffer {
                b.fill(0x41);
            }
        }
        let r = if object == CK_UNAVAILABLE_INFORMATION {
            Err(Error(CKR_ATTRIBUTE_TYPE_INVALID))
        } else {
            Ok(())
        };
        (r, vec![object; wanted.len()])
    }
    fn find_init(&self, session: CK_SESSION_HANDLE, attributes: &[Attribute]) -> Result {
        self.log(format!("find {session} {attributes:?}"));
        Ok(())
    }
    fn find_next(&self, session: CK_SESSION_HANDLE) -> Result<Option<CK_OBJECT_HANDLE>> {
        Ok((session != 0).then_some(77))
    }
    fn find_final(&self, _: CK_SESSION_HANDLE) -> Result {
        Err(Error(0x1234_5678_9abc))
    }
    fn decrypt_init(
        &self,
        session: CK_SESSION_HANDLE,
        mechanism: &Mechanism<'_>,
        key: CK_OBJECT_HANDLE,
    ) -> Result {
        self.log(format!("decrypt {session} {mechanism:?} {key}"));
        Ok(())
    }
    /// The session is the size of the result.
    fn decrypt(&self, n: CK_SESSION_HANDLE, data: &[u8], out: &mut [u8]) -> (Result, CK_ULONG) {
        out.fill(data.first().copied().unwrap_or_default());
        let r = if n > out.len() as CK_ULONG && n < 1000 {
            Err(Error(CKR_BUFFER_TOO_SMALL))
        } else {
            Ok(())
        };
        (r, n)
    }
    fn derive_key(
        &self,
        session: CK_SESSION_HANDLE,
        mechanism: &Mechanism<'_>,
        key: CK_OBJECT_HANDLE,
        template: &[Attribute],
    ) -> Result<CK_OBJECT_HANDLE> {
        self.log(format!("derive {session} {mechanism:?} {key} {template:?}"));
        Ok(5)
    }
    fn random(&self, _: CK_SESSION_HANDLE, out: &mut [u8]) -> Result {
        out.fill(9);
        Ok(())
    }
}

fn server(calls: &Fake) -> Server<'_> {
    Server(Ok(calls))
}

/// Calls the function with a client of the module, and returns how the module was called.
fn with_client<T>(calls: Fake, f: impl FnOnce(&Remote) -> T) -> (T, Vec<String>) {
    let (client, other) = UnixStream::pair().unwrap();
    std::thread::scope(|scope| {
        let ended = scope.spawn(move || {
            server(&calls).run(&OwnedFd::from(other).into()).unwrap();
            calls.0.into_inner()
        });
        let r = f(&Remote::connected(OwnedFd::from(client).into()));
        (r, ended.join().unwrap())
    })
}

/// What the client gets is what the module has said, and the other way round.
#[test]
fn both_ends() {
    let template = [
        Attribute::new(CKA_TOKEN, &[0]),
        Attribute::ulong(CKA_CLASS, 300),
        Attribute::new(CKA_LABEL, b"a label"),
        Attribute::new(CKA_ID, b""),
    ];
    let oaep = Mechanism::RsaPkcsOaep {
        hash: CKM_SHA256,
        mgf: CKG_MGF1_SHA256,
    };
    let fake = Fake::default();
    let ((), log) = with_client(Fake::default(), |r| {
        assert_eq!(r.info().unwrap(), fake.info().unwrap());
        assert_eq!(r.slot_count(), Ok(3));
        let mut slots = [0; 4];
        assert_eq!(r.slots(&mut slots), Ok(3));
        assert_eq!(slots, [1, 2, CK_ULONG::MAX, 0]);
        assert_eq!(r.slots(&mut slots[..3]), Ok(3));
        assert_eq!(r.slots(&mut slots[..2]), Err(Error(CKR_BUFFER_TOO_SMALL)));
        assert_eq!(r.slot_info(4).unwrap(), fake.slot_info(4).unwrap());
        assert_eq!(r.token_info(4).unwrap(), fake.token_info(4).unwrap());
        assert_eq!(r.token_info(9).err(), Some(Error(CKR_TOKEN_NOT_PRESENT)));
        let info = r.mechanism_info(1, CKM_ECDH1_DERIVE).unwrap();
        assert_eq!(info, fake.mechanism_info(1, CKM_ECDH1_DERIVE).unwrap());
        assert_eq!(r.open_session(2, 4), Ok(204));
        assert_eq!(r.session_info(6).unwrap(), fake.session_info(6).unwrap());
        for pin in [None, Some(&b"1234"[..]), Some(b"")] {
            r.login(1, CKU_USER, pin).unwrap();
        }
        r.find_init(1, &template).unwrap();
        assert_eq!(r.find_next(1), Ok(Some(77)));
        assert_eq!(r.find_next(0), Ok(None));
        assert_eq!(r.find_final(1), Err(Error(0x1234_5678_9abc)));
        r.decrypt_init(1, &Mechanism::RsaPkcs, 2).unwrap();
        r.decrypt_init(1, &oaep, 2).unwrap();
        let mut out = [0; 8];
        assert_eq!(r.decrypt(3, b"x", &mut out), (Ok(()), 3));
        assert_eq!(&out, b"xxx\0\0\0\0\0");
        assert_eq!(r.decrypt(0, b"", &mut []), (Ok(()), 0));
        let too_small = Err(Error(CKR_BUFFER_TOO_SMALL));
        assert_eq!(r.decrypt(9, b"x", &mut out), (too_small, 9));
        assert_eq!(
            r.decrypt(1000, b"x", &mut out).0,
            Err(Error(CKR_GENERAL_ERROR))
        );
        let mechanism = Mechanism::Ecdh1Derive {
            public_data: b"point",
        };
        assert_eq!(r.derive_key(1, &mechanism, 2, &template), Ok(5));
        r.random(1, &mut out).unwrap();
        assert_eq!(out, [9; 8]);
        r.destroy_object(1, 5).unwrap();
        r.close_session(1).unwrap();
        r.finalize().unwrap();
    });
    let expected = Fake::default();
    for pin in [None, Some(&b"1234"[..]), Some(b"")] {
        expected.login(1, CKU_USER, pin).unwrap();
    }
    expected.find_init(1, &template).unwrap();
    expected.decrypt_init(1, &Mechanism::RsaPkcs, 2).unwrap();
    expected.decrypt_init(1, &oaep, 2).unwrap();
    let mechanism = Mechanism::Ecdh1Derive {
        public_data: b"point",
    };
    expected.derive_key(1, &mechanism, 2, &template).unwrap();
    expected.destroy_object(1, 5).unwrap();
    expected.close_session(1).unwrap();
    expected.finalize().unwrap();
    assert_eq!(log, expected.0.into_inner());
}

/// The sizes of a label with room for 4 bytes, a class with room for 8 and whether it is on a token
#[test]
fn sizes_of_attributes() {
    let ask = |size| {
        with_client(Fake::default(), |r| {
            let (mut label, mut class) = ([0; 4], [0; 8]);
            let mut wanted = [
                (CKA_LABEL, Some(&mut label[..])),
                (CKA_CLASS, Some(&mut class[..])),
                (CKA_TOKEN, None),
            ];
            let (r, sizes) = r.attributes(1, size, &mut wanted);
            (r, sizes, label)
        })
        .0
    };
    const GONE: CK_ULONG = CK_UNAVAILABLE_INFORMATION;
    assert_eq!(ask(1).0, Err(Error(CKR_DEVICE_ERROR)));
    assert_eq!(ask(0), (Ok(()), vec![0; 3], [0; 4]));
    let missing = Err(Error(CKR_ATTRIBUTE_TYPE_INVALID));
    assert_eq!(ask(GONE), (missing, vec![GONE; 3], [0; 4]));
    // Without an answer to the rest of the question
    for more in [5, 8, 9, 1 << 40, GONE - 1] {
        assert_eq!(ask(more).0, Err(Error(CKR_GENERAL_ERROR)), "{more}");
    }
}

/// `test_find_objects()` of p11-kit asks for all objects at once.
#[test]
fn several_objects() {
    let calls = Fake::default();
    let find = |session, room| {
        let r = request(Function::FindObjects, |w| {
            w.ulong(session);
            w.u32(room);
        });
        let answer = server(&calls).answer(&Reader::new(r)).unwrap();
        let answer = Reader::new(answer.data().to_vec());
        assert_eq!(answer.function(Function::answer), Ok(Function::FindObjects));
        let mut objects = vec![0; 2000];
        let n = answer.ulong_array(Some(&mut objects)).unwrap();
        objects.truncate(n as usize);
        objects
    };
    assert_eq!(find(1, 5), [77; 5]);
    assert_eq!(find(0, 5), []);
    assert_eq!(find(1, 0), []);
    assert_eq!(find(1, u32::MAX), [77; 1024]);
}

fn request(f: Function, arguments: impl FnOnce(&mut Writer)) -> Vec<u8> {
    let mut w = Writer::request(f);
    arguments(&mut w);
    w.data().to_vec()
}

#[test]
fn starting() {
    let start = |handshake: &[u8], reserved: Option<&CStr>| {
        request(Function::Initialize, |w| {
            w.byte_array(Some(handshake));
            w.u8(reserved.is_some().into());
            w.byte_array(reserved.map(CStr::to_bytes_with_nul));
        })
    };
    let ask = |server: &Server<'_>, request: Vec<u8>| {
        let answer = server.answer(&Reader::new(request)).unwrap();
        let answer = Reader::new(answer.data().to_vec());
        match answer.function(Function::answer).unwrap() {
            Function::Error => Err(Error(answer.ulong().unwrap())),
            _ => Ok(()),
        }
    };
    let calls = Fake::default();
    assert_eq!(ask(&server(&calls), start(HANDSHAKE, None)), Ok(()));
    assert_eq!(ask(&server(&calls), start(HANDSHAKE, Some(c"a=b"))), Ok(()));
    let failed = Err(Error(CKR_GENERAL_ERROR));
    assert_eq!(ask(&server(&calls), start(b"something else", None)), failed);
    let unmanaged = request(Function::InitializeUnmanaged, |_| {});
    assert_eq!(ask(&server(&calls), unmanaged), Ok(()));
    let loaded = request(Function::Loaded, |_| {});
    assert_eq!(ask(&server(&calls), loaded.clone()), Ok(()));
    let log = calls.0.into_inner();
    assert_eq!(
        log,
        ["initialize None", "initialize Some(\"a=b\")", "unmanaged"]
    );
    // One that could not be loaded says so to whatever it is asked.
    let nothing = Server(failed.map(|()| unreachable!()));
    assert_eq!(ask(&nothing, loaded), failed);
    assert_eq!(ask(&nothing, start(HANDSHAKE, None)), failed);
    assert_eq!(ask(&nothing, request(Function::GetInfo, |_| {})), failed);
}

#[test]
fn broken_requests() {
    let calls = Fake::default();
    let answer = |data: Vec<u8>| {
        let answer = server(&calls).answer(&Reader::new(data))?;
        let answer = Reader::new(answer.data().to_vec());
        Some(match answer.function(Function::answer).unwrap() {
            Function::Error => answer.ulong().unwrap(),
            _ => CKR_OK,
        })
    };
    // Nothing that one could answer to
    assert_eq!(answer(vec![]), None);
    assert_eq!(answer(vec![0, 0, 0, 3]), None);
    assert_eq!(answer(vec![0, 0, 0, 3, 0, 0, 0, 1, b'u']), None);
    assert_eq!(answer(request(Function::Error, |_| {})), None);
    // Too short, and too long
    for (f, n) in [
        (Function::GetSlotInfo, 1),
        (Function::Login, 0),
        (Function::GetSessionInfo, 3),
        (Function::GetInfo, 1),
        (Function::DeriveKey, 0),
    ] {
        let r = request(f, |w| (0..n).for_each(|_| w.ulong(1)));
        let expected = if n == 1 && f == Function::GetSlotInfo {
            CKR_OK
        } else {
            CKR_DEVICE_ERROR
        };
        assert_eq!(answer(r), Some(expected), "{f:?}");
    }
    // Room for more than anybody needs
    let decrypt = request(Function::Decrypt, |w| {
        w.ulong(1);
        w.byte_array(None);
        w.u32(0x7fff_ffff);
    });
    assert_eq!(answer(decrypt), Some(CKR_HOST_MEMORY));
    let attributes = request(Function::GetAttributeValue, |w| {
        w.ulong(1);
        w.ulong(2);
        w.u32(100);
        for _ in 0..100 {
            w.u32(3);
            w.u32(1 << 20);
        }
    });
    assert_eq!(answer(attributes), Some(CKR_HOST_MEMORY));
    let find = request(Function::FindObjectsInit, |w| {
        w.ulong(1);
        w.u32(u32::MAX);
    });
    assert_eq!(answer(find), Some(CKR_HOST_MEMORY));
    let slots = |only_with_token, room| {
        request(Function::GetSlotList, |w| {
            w.u8(only_with_token);
            w.u32(room);
        })
    };
    assert_eq!(answer(slots(0, 1 << 30)), Some(CKR_HOST_MEMORY));
    assert_eq!(answer(slots(1, 0)), Some(CKR_FUNCTION_NOT_SUPPORTED));
    // Mechanisms: AES, and OAEP with a label
    let init = |mechanism: u32, label: &[u8]| {
        request(Function::DecryptInit, |w| {
            w.ulong(1);
            w.u32(mechanism);
            w.u8(1);
            for n in [1, 2, 1] {
                w.ulong(n);
            }
            w.bytes(Some(label));
            w.ulong(3);
        })
    };
    assert_eq!(answer(init(0x1082, b"")), Some(CKR_MECHANISM_INVALID));
    assert_eq!(answer(init(9, b"x")), Some(CKR_MECHANISM_PARAM_INVALID));
    assert_eq!(answer(init(9, b"")), Some(CKR_OK));
    assert_eq!(calls.0.borrow().len(), 1);
}

/// One of each
pub fn requests() -> Vec<Vec<u8>> {
    let attributes = [
        Attribute::new(CKA_LABEL, b"label"),
        Attribute::ulong(CKA_CLASS, 3),
    ];
    let mechanism = Mechanism::Ecdh1Derive {
        public_data: b"abc",
    };
    let empty = [
        Function::Finalize,
        Function::GetInfo,
        Function::Error,
        Function::Loaded,
        Function::InitializeUnmanaged,
    ];
    let numbers = [
        (Function::GetSlotInfo, 1),
        (Function::GetTokenInfo, 1),
        (Function::GetMechanismInfo, 2),
        (Function::OpenSession, 2),
        (Function::CloseSession, 1),
        (Function::GetSessionInfo, 1),
        (Function::DestroyObject, 2),
        (Function::FindObjectsFinal, 1),
    ];
    let mut all: Vec<_> = empty.map(|f| request(f, |_| {})).to_vec();
    all.extend(numbers.map(|(f, n)| request(f, |w| (0..n).for_each(|_| w.ulong(1)))));
    all.extend([
        request(Function::Initialize, |w| {
            w.byte_array(Some(HANDSHAKE));
            w.u8(1);
            w.byte_array(Some(b"x\0"));
        }),
        request(Function::GetSlotList, |w| {
            w.u8(0);
            w.u32(4);
        }),
        request(Function::Login, |w| {
            w.ulong(1);
            w.ulong(CKU_USER);
            w.byte_array(Some(b"1234"));
        }),
        request(Function::GetAttributeValue, |w| {
            w.ulong(1);
            w.ulong(8);
            w.u32(2);
            for n in [CKA_LABEL as u32, 20, CKA_CLASS as u32, 8] {
                w.u32(n);
            }
        }),
        request(Function::FindObjectsInit, |w| {
            w.ulong(1);
            w.attributes(&attributes);
        }),
        request(Function::FindObjects, |w| {
            w.ulong(1);
            w.u32(1);
        }),
        request(Function::DecryptInit, |w| {
            w.ulong(1);
            w.mechanism(&mechanism);
            w.ulong(1);
        }),
        request(Function::Decrypt, |w| {
            w.ulong(1);
            w.byte_array(Some(b"data"));
            w.u32(16);
        }),
        request(Function::DeriveKey, |w| {
            w.ulong(1);
            w.mechanism(&mechanism);
            w.ulong(1);
            w.attributes(&attributes);
        }),
        request(Function::GenerateRandom, |w| {
            w.ulong(1);
            w.u32(16);
        }),
    ]);
    all
}

/// Whatever the request is, there is an answer that a client understands, or none.
pub fn with_request(data: &[u8]) {
    let calls = Fake::default();
    let Some(answer) = server(&calls).answer(&Reader::new(data.to_vec())) else {
        return;
    };
    let answer = Reader::new(answer.data().to_vec());
    match answer.function(Function::answer).unwrap() {
        Function::Error => {
            answer.ulong().unwrap();
            answer.end().unwrap();
        }
        f => {
            let asked = Reader::new(data.to_vec());
            assert_eq!(asked.function(Function::request), Ok(f));
        }
    }
}
