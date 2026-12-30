//! Secrets do not stay in memory that was given back.

use fuzz_harness::leaks;
use sd_basic::hexdecoct::{base64mem, unhexmem};
use sd_basic::memory_util::Erased;

use super::context::tests::{Fake, context_of};
use super::*;
use crate::tss::esys::Tr;
use crate::tss::hash::{hmac, kdfa, kdfe};
use crate::tss::*;

const DATA: &[u8] = b"the data that someone has sealed";
const AUTH: &[u8] = b"authorization, which is a secret";

/// Refuses everything, but only after it was sent.
fn refusing() -> Tpm2Context {
    context_of(Fake(|_, _: &[u8]| Err(TPM2_RC_FAILURE), 0))
}

fn template() -> TpmtPublic {
    TpmtPublic {
        name_alg: TPM2_ALG_SHA256,
        object_attributes: 0,
        auth_policy: vec![0; 32],
        parameters: TpmuPublicParms::KeyedHash {
            scheme: TpmtScheme::NULL,
        },
        unique: TpmuPublicId::KeyedHash(Vec::new()),
    }
}

#[test]
fn the_watch_finds_something() {
    assert_eq!(leaks(&[DATA], || DATA.to_vec()), 1);
    assert_eq!(leaks(&[DATA], || Erased::from(DATA.to_vec())), 0);
    let grown = || {
        let mut v = DATA.to_vec();
        v.push(0);
        Erased::from(v)
    };
    assert_eq!(leaks(&[DATA], grown), 1);
}

#[test]
fn commands() {
    let c = refusing();
    let parent = Tpm2Handle::permanent(TPM2_RH_OWNER);
    parent.tr().set_auth(AUTH);
    let sensitive = TpmsSensitiveCreate {
        user_auth: AUTH.to_vec().into(),
        data: DATA.to_vec().into(),
    };
    let secrets = [DATA, AUTH];
    let create = || tpm2_create(&c, &parent, None, &template(), Some(&sensitive)).is_err();
    assert_eq!(leaks(&secrets, create), 0);
    let primary =
        || tpm2_create_primary(&c, None, TPM2_RH_OWNER, &template(), Some(&sensitive)).is_err();
    assert_eq!(leaks(&secrets, primary), 0);
    let seal = || tpm2_seal_data(&c, DATA, &parent, None, None).is_err();
    assert_eq!(leaks(&secrets, seal), 0);
    let load = || tpm2_hmac_key_from_pin(&c, None, DATA).is_err();
    assert_eq!(leaks(&secrets, load), 0);
    let write = || {
        let (nv, password) = (parent.tr(), Tr::password());
        let sessions = [Some(&password), None, None];
        c.esys().nv_write(nv, nv, sessions, DATA, 0).is_err()
    };
    // What is in an index is none.
    assert_eq!(leaks(&[AUTH], write), 0);
}

/// Without a TPM, for one with this key.
#[test]
fn calculated_seal() {
    let hex = |s: &str| unhexmem(s).unwrap();
    let point = TpmsEccPoint {
        x: hex("ae39c4b812ec225f6b869870caf5cd3e18f88c19cf0d79f22742bd532acd81de"),
        y: hex("92e40e764fea12bed9028fa66b9788571b7c004145e9a01952fad1eab51a8be5"),
    };
    let parent = TpmtPublic {
        parameters: TpmuPublicParms::Ecc {
            symmetric: TpmtSymDef::AES_128_CFB,
            scheme: TpmtScheme::NULL,
            curve_id: TPM2_ECC_NIST_P256,
            kdf: TpmtScheme::NULL,
        },
        unique: TpmuPublicId::Ecc(point),
        ..template()
    };
    let pin = std::str::from_utf8(AUTH).unwrap();
    let auth = tpm2_auth_value_from_pin(TPM2_ALG_SHA256, pin).unwrap();
    let seal = || tpm2_calculate_seal(0, &parent, None, Some(DATA), None, Some(pin)).unwrap();
    assert_eq!(leaks(&[DATA, &auth], seal), 0);
}

#[test]
fn derived_keys() {
    let a = TPM2_ALG_SHA256;
    let derived = kdfa(a, DATA, "STORAGE", b"name", &[], 480).unwrap();
    let again = || kdfa(a, DATA, "STORAGE", b"name", &[], 480).map(Erased::from);
    assert_eq!(leaks(&[DATA, &derived], again), 0);
    // The end of the second block is cut off.
    let bits = 384u32;
    let parts: [&[u8]; 5] = [
        &[0, 0, 0, 2],
        b"STORAGE",
        &[0],
        b"name",
        &bits.to_be_bytes(),
    ];
    let block = hmac(a, DATA, &parts).unwrap();
    let cut = kdfa(a, DATA, "STORAGE", b"name", &[], bits as usize).unwrap();
    assert_eq!((cut.len(), &cut[32..]), (48, &block[..16]));
    let again = || kdfa(a, DATA, "STORAGE", b"name", &[], bits as usize).map(Erased::from);
    assert_eq!(leaks(&[DATA, &block], again), 0);

    let derived = kdfe(a, DATA, "SECRET", b"u", b"v", 480).unwrap();
    let again = || kdfe(a, DATA, "SECRET", b"u", b"v", 480).map(Erased::from);
    assert_eq!(leaks(&[DATA, &derived], again), 0);
    assert_eq!(leaks(&[DATA], || hmac(a, DATA, &[b"message"])), 0);

    let key = tpm2_util_pbkdf2_hmac_sha256(DATA, AUTH);
    let again = || {
        let key = tpm2_util_pbkdf2_hmac_sha256(DATA, AUTH);
        Erased::from(base64mem(&*key).into_bytes())
    };
    assert_eq!(leaks(&[&key, base64mem(&*key).as_bytes()], again), 0);
}

#[test]
fn authorization_from_a_pin() {
    let pin = std::str::from_utf8(DATA).unwrap();
    let auth = tpm2_auth_value_from_pin(TPM2_ALG_SHA256, pin).unwrap();
    let c = refusing();
    let set = || tpm2_set_auth(&c, &Tpm2Handle::permanent(TPM2_RH_OWNER), Some(pin));
    assert_eq!(leaks(&[DATA, &auth], set), 0);
}
