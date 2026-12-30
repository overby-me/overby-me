//! The cases of p11-kit's test-modules.c, test-managed.c and test-init.c that are about loading, starting and ending modules, and modules that
//! break the rules. Not there: threads, forks and modules that call p11-kit again, functions to ask for flags and options, trusted modules.

use std::cell::Cell;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use super::config::{Temporary, fixtures};
use crate::module::Calls;
use crate::remote::Remote;
use crate::serve::Server;
use crate::*;

thread_local! {
    static THROUGH_PROTOCOL: Cell<bool> = const { Cell::new(false) };
}

/// Once as the option for drivers says, and once with each call through the protocol, with the module in another thread.
fn both(f: impl Fn()) {
    f();
    THROUGH_PROTOCOL.set(true);
    f();
    THROUGH_PROTOCOL.set(false);
}

/// Has the module behind a server. Only that calls it after this.
fn behind_server(calls: Box<dyn Calls>) -> Remote {
    struct Moved(Box<dyn Calls>);
    // SAFETY: a module may be called by any thread, and only this one does.
    unsafe impl Send for Moved {}
    let moved = Moved(calls);
    let (client, server) = UnixStream::pair().unwrap();
    std::thread::spawn(move || {
        let moved = moved;
        let server = OwnedFd::from(server).into();
        Server(Ok(&*moved.0)).run(&server).unwrap();
    });
    Remote::connected(OwnedFd::from(client).into())
}

/// `examples/pkcs11_test_module.rs`, which `cargo test` builds along with the tests.
fn module_file() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    exe.ancestors()
        .map(|d| d.join("examples/libpkcs11_test_module.so"))
        .find(|p| p.exists())
        .expect("build the examples first")
}

/// A copy, since the same file is the same module.
fn install(t: &Temporary, file: &str) {
    std::fs::create_dir_all(t.0.join("libraries")).unwrap();
    std::fs::copy(module_file(), t.0.join("libraries").join(file)).unwrap();
}

/// Configures one module of this kind, with these other settings.
fn configure(name: &str, kind: &str, settings: &str) -> Temporary {
    let t = Temporary::new(&format!("{name}-{kind}"));
    install(&t, &format!("m--{kind}.so"));
    t.write(
        "package/m.module",
        format!("module: m--{kind}.so\n{settings}"),
    );
    t
}

fn load_for(t: &Temporary, program: &str) -> Result<Modules> {
    let mut modules = Modules::load_for(&t.directories(), true, program.as_bytes())?;
    if THROUGH_PROTOCOL.get() {
        for m in modules.modules_mut() {
            let nothing = Box::new(Remote::new(b"unix:path=/nowhere", b"").unwrap());
            m.calls = Box::new(behind_server(std::mem::replace(&mut m.calls, nothing)));
        }
    }
    Ok(modules)
}

fn names(modules: &Modules) -> Vec<String> {
    modules
        .modules()
        .iter()
        .map(|m| m.name().into_owned())
        .collect()
}

/// Calls the function with a session of the only module.
fn with_session<T>(t: &Temporary, f: impl FnOnce(&Session<'_>) -> T) -> T {
    let modules = load_for(t, "test").unwrap();
    let session = modules.modules()[0].open_session(7).unwrap();
    f(&session)
}

fn kind<T>(name: &str, kind: &str, f: impl FnOnce(&Session<'_>) -> T) -> T {
    with_session(&configure(name, kind, ""), f)
}

fn find(s: &Session<'_>, attributes: &[Attribute]) -> Vec<CK_OBJECT_HANDLE> {
    let mut found = Vec::new();
    s.find(attributes, |o| {
        found.push(o);
        Ok::<_, ()>(true)
    })
    .unwrap();
    found
}

#[test]
fn upstream_modules() {
    let t = Temporary::new("upstream");
    fixtures(&t);
    for name in ["one", "two", "three", "four"] {
        install(&t, &format!("mock-{name}.so"));
    }
    let load = |program| names(&load_for(&t, program).unwrap());
    // The order of priority, and one of two names for the same library
    assert_eq!(load("test-enable"), ["four", "three", "one", "two.badname"]);
    assert_eq!(load("test"), ["four", "one", "two.badname"]);
    assert_eq!(load("test-disable"), ["one", "two.badname"]);

    // It is critical, but only there for this program.
    assert_eq!(
        load_for(&t, "test-modules").err(),
        Some(Error(CKR_GENERAL_ERROR))
    );
    install(&t, "mock-seven--init-already.so");
    t.write(
        "system/modules/seven.module",
        "module: mock-seven--init-already.so\ncritical: yes\nenable-in: test-modules\n",
    );
    assert_eq!(
        load("test-modules"),
        ["four", "one", "seven", "two.badname"]
    );
}

#[test]
fn failing_modules() {
    for (kind, e) in [
        ("init-fails", CKR_GENERAL_ERROR),
        ("list-fails", CKR_GENERAL_ERROR),
        ("list-null", CKR_GENERAL_ERROR),
        ("interface-fails", CKR_GENERAL_ERROR),
        ("interface-null", CKR_GENERAL_ERROR),
    ] {
        let t = configure("failing", kind, "");
        assert_eq!(names(&load_for(&t, "test").unwrap()), [""; 0], "{kind}");
        t.write("system/modules/m.module", "critical: yes");
        assert_eq!(load_for(&t, "test").err(), Some(Error(e)), "{kind}");
    }
    let t = Temporary::new("missing-library");
    t.write("package/m.module", "module: nowhere.so");
    t.write("package/n.module", "critical: yes");
    assert!(names(&load_for(&t, "test").unwrap()).is_empty());
    t.write("package/m.module", "module: nowhere.so\ncritical: yes");
    assert!(load_for(&t, "test").is_err());
    t.write("package/m.module", "no colon");
    assert!(load_for(&t, "test").is_err());
    // One of two for the same file, which is none that could be loaded
    t.write(
        "package/m.module",
        format!("module: {}\ncritical: yes", t.0.display()),
    );
    t.write("package/n.module", format!("module: {}", t.0.display()));
    assert!(load_for(&t, "test").is_err());
}

#[test]
fn working_module() {
    both(|| {
        for (kind, settings) in [("", ""), ("version3", ""), ("", "managed: no")] {
            let t = configure(&format!("working{}", settings.len()), kind, settings);
            let modules = load_for(&t, "test").unwrap();
            let m = &modules.modules()[0];
            assert_eq!(m.slots().unwrap(), [8, 7]);
            assert_eq!(m.token_info(8).err(), Some(Error(CKR_TOKEN_NOT_PRESENT)));
            let uri = Uri::from(&m.token_info(7).unwrap());
            assert_eq!(
                uri.to_string(),
                "pkcs11:model=Model%20T;manufacturer=Test;serial=0815;token=Test%20token"
            );
            assert!(
                Uri::from(&m.slot_info(7).unwrap())
                    .to_string()
                    .contains("A%20slot")
            );
            assert!(
                Uri::from(&m.info().unwrap())
                    .to_string()
                    .contains("library-version=1.2")
            );

            let s = m.open_session(7).unwrap();
            assert_eq!(s.login(Some(b"12")), Err(Error(CKR_PIN_INCORRECT)));
            assert_eq!(s.login(None), Err(Error(CKR_PIN_INCORRECT)));
            s.login(Some(b"1234")).unwrap();
            assert_eq!(
                find(&s, &[Attribute::ulong(CKA_CLASS, CKO_PRIVATE_KEY)]),
                [1]
            );
            assert_eq!(find(&s, &[]), [1, 2]);

            let (r, sizes) = s.attribute_values(1, [(CKA_LABEL, None), (CKA_VALUE, None)]);
            assert_eq!(r, Err(Error(CKR_ATTRIBUTE_TYPE_INVALID)));
            assert_eq!(sizes, [3, CK_UNAVAILABLE_INFORMATION]);
            assert_eq!(&s.attribute(1, CKA_LABEL, 3).unwrap()[..], b"Key");
            // Less than there is room for
            assert_eq!(&s.attribute(1, CKA_LABEL, 9).unwrap()[..], b"Key");

            s.decrypt_init(&Mechanism::RsaPkcs, 1).unwrap();
            assert_eq!(&s.decrypt(b"secret!").unwrap()[..], b"secret");
            let public_data = &[4, 5, 6];
            let mechanism = Mechanism::Ecdh1Derive { public_data };
            let key = s
                .derive_key(&mechanism, 1, &[Attribute::new(CKA_TOKEN, &[0])])
                .unwrap();
            let value = s.attribute(key, CKA_VALUE, 15).unwrap();
            assert_eq!(&value[..], b"a shared secret");
            s.destroy_object(key).unwrap();
            let mut random = [0; 9];
            s.random(&mut random).unwrap();
            assert_eq!(random, [0x5a; 9]);
            assert_eq!(s.info().unwrap().slotID, 7);
            s.close().unwrap();
        }
    });
}

#[test]
fn module_without_functions() {
    both(|| {
        let t = configure("none", "no-functions", "");
        let modules = load_for(&t, "test").unwrap();
        let m = &modules.modules()[0];
        let missing = Some(Error(CKR_FUNCTION_NOT_SUPPORTED));
        assert_eq!(m.info().err(), missing);
        assert_eq!(m.slots().err(), missing);
        assert_eq!(m.slot_info(7).err(), missing);
        assert_eq!(m.open_session(7).err(), missing);
    });
}

#[test]
fn odd_slots() {
    both(|| {
        let slots = |kind| {
            let t = configure("slots", kind, "");
            let modules = load_for(&t, "test").unwrap();
            modules.modules()[0].slots()
        };
        assert_eq!(slots("slots-none"), Ok(vec![]));
        assert_eq!(slots("slots-huge"), Err(Error(CKR_HOST_MEMORY)));
        assert_eq!(slots("slots-grow"), Err(Error(CKR_BUFFER_TOO_SMALL)));
        assert_eq!(slots("slots-more"), Ok(vec![8, 7]));
    });
}

#[test]
fn odd_texts() {
    both(|| {
        let t = configure("texts", "garbage", "");
        let modules = load_for(&t, "test").unwrap();
        let info = modules.modules()[0].token_info(7).unwrap();
        let uri = Uri::from(&info).to_string();
        assert!(uri.contains(&format!("token={}", "%FF".repeat(32))));
        assert!(Uri::parse(&uri, For::ANY).unwrap().matches_token(&info));
    });
}

#[test]
fn odd_attributes() {
    both(|| {
        let internal = Err(Error(CKR_GENERAL_ERROR));
        kind("attributes", "attribute-huge", |s| {
            let (r, sizes) = s.attribute_values(1, [(CKA_LABEL, None)]);
            assert_eq!((r, sizes), (internal, [CK_UNAVAILABLE_INFORMATION]));
        });
        // What the module says about the size is one thing, how much it returns another.
        kind("attributes", "attribute-large", |s| {
            let (r, [size]) = s.attribute_values(1, [(CKA_LABEL, None)]);
            assert_eq!((r, size), (Ok(()), 1003));
            assert_eq!(&s.attribute(1, CKA_LABEL, size).unwrap()[..], b"Key");
            assert_eq!(
                s.attribute(1, CKA_LABEL, CK_ULONG::MAX - 1).err(),
                Some(Error(CKR_HOST_MEMORY))
            );
        });
        kind("attributes", "attribute-more", |s| {
            let mut buffer = [0; 8];
            let (r, _) = s.attribute_values(1, [(CKA_LABEL, Some(&mut buffer))]);
            assert_eq!(r, internal);
            assert_eq!(
                s.attribute(1, CKA_LABEL, 3).err(),
                Some(Error(CKR_GENERAL_ERROR))
            );
        });
        // An attribute that is gone in between
        kind("attributes", "", |s| {
            assert_eq!(
                s.attribute(1, CKA_VALUE, 3).err(),
                Some(Error(CKR_ATTRIBUTE_TYPE_INVALID))
            );
        });
    });
}

#[test]
fn odd_decryption() {
    both(|| {
        let decrypt = |k| kind("decrypt", k, |s| s.decrypt(b"secret!").map(|e| e.to_vec()));
        assert_eq!(decrypt(""), Ok(b"secret".to_vec()));
        assert_eq!(decrypt("decrypt-asks"), Ok(b"secret".to_vec()));
        assert_eq!(decrypt("decrypt-more"), Err(Error(CKR_GENERAL_ERROR)));
        assert_eq!(decrypt("decrypt-huge"), Err(Error(CKR_BUFFER_TOO_SMALL)));
        assert_eq!(decrypt("decrypt-grows"), Err(Error(CKR_BUFFER_TOO_SMALL)));
    });
}

#[test]
fn odd_searches() {
    both(|| {
        kind("search", "find-more", |s| {
            assert_eq!(find(s, &[]), [1, 2]);
        });
        kind("search", "find-endless", |s| {
            let mut n = 0u32;
            let r = s.find(&[], |_| {
                n += 1;
                Ok::<_, ()>(true)
            });
            assert!(matches!(r, Err(FindError::Next(Error(CKR_GENERAL_ERROR)))));
            assert!(n >= 65536);
        });
    });
}

#[test]
fn layout() {
    // As gcc lays them out on 64 bit.
    assert_eq!(size_of::<CK_INFO>(), 88);
    assert_eq!(size_of::<CK_SLOT_INFO>(), 112);
    assert_eq!(size_of::<CK_TOKEN_INFO>(), 208);
    assert_eq!(size_of::<CK_FUNCTION_LIST>(), 8 * 69);
    assert_eq!(size_of::<CK_C_INITIALIZE_ARGS>(), 48);
}

/// What takes the whole program along if the module is in it
#[cfg(driver_host)]
#[test]
fn broken_drivers() {
    let load = |kind| load_for(&configure("broken", kind, ""), "test").unwrap();
    for kind in ["crashes", "exits"] {
        let modules = load(kind);
        let m = &modules.modules()[0];
        assert_eq!(m.slots(), Ok(vec![8, 7]));
        for _ in 0..2 {
            assert_eq!(m.info().err(), Some(Error(CKR_DEVICE_ERROR)), "{kind}");
        }
        assert_eq!(m.slots(), Err(Error(CKR_DEVICE_ERROR)));
    }
    let modules = load("prints");
    let m = &modules.modules()[0];
    assert!(m.info().is_ok());
    assert_eq!(m.slots(), Ok(vec![8, 7]));
}

/// All ways in which modules are loaded at once, to see that ending them is no problem either.
#[test]
fn endings() {
    let t = Temporary::new("endings");
    for (i, kind) in [
        "",
        "close-fails",
        "finalize-fails",
        "init-already",
        "garbage",
    ]
    .into_iter()
    .enumerate()
    {
        install(&t, &format!("m{i}--{kind}.so"));
        t.write(
            &format!("package/m{i}.module"),
            format!("module: m{i}--{kind}.so\npriority: {i}\nx-init-reserved: text {i}"),
        );
    }
    let modules = load_for(&t, "test").unwrap();
    assert_eq!(names(&modules), ["m4", "m3", "m2", "m1", "m0"]);
    for m in modules.modules() {
        let _open_until_the_end = m.open_session(7).unwrap();
        let closed = m.open_session(7).unwrap().close();
        assert_eq!(closed.is_err(), m.name() == "m1");
    }
}
