//! These need a TPM that nobody else uses, a swtpm: they are run with `--ignored`, and its device string in
//! $SYSTEMD_TPM2_DEVICE_TEST.

use super::*;
use crate::tss::tcti;

fn esys() -> Esys {
    let device = std::env::var("SYSTEMD_TPM2_DEVICE_TEST").expect("no TPM to test with");
    let (driver, param) = device.split_once(':').unwrap();
    Esys::new(tcti::open(driver, param).unwrap())
}

const PASSWORD: fn() -> Tr = Tr::password;

fn srk_template(rsa: bool) -> TpmtPublic {
    let symmetric = TpmtSymDef::AES_128_CFB;
    TpmtPublic {
        name_alg: TPM2_ALG_SHA256,
        object_attributes: TPMA_OBJECT_RESTRICTED
            | TPMA_OBJECT_DECRYPT
            | TPMA_OBJECT_FIXEDTPM
            | TPMA_OBJECT_FIXEDPARENT
            | TPMA_OBJECT_SENSITIVEDATAORIGIN
            | TPMA_OBJECT_USERWITHAUTH,
        auth_policy: Vec::new(),
        parameters: if rsa {
            TpmuPublicParms::Rsa {
                symmetric,
                scheme: TpmtScheme::NULL,
                key_bits: 2048,
                exponent: 0,
            }
        } else {
            TpmuPublicParms::Ecc {
                symmetric,
                scheme: TpmtScheme::NULL,
                curve_id: TPM2_ECC_NIST_P256,
                kdf: TpmtScheme::NULL,
            }
        },
        unique: if rsa {
            TpmuPublicId::Rsa(Vec::new())
        } else {
            TpmuPublicId::Ecc(TpmsEccPoint::default())
        },
    }
}

#[test]
#[ignore = "needs a TPM"]
fn capabilities_and_random() {
    let e = esys();
    let (_, c) = e
        .get_capability(TPM2_CAP_TPM_PROPERTIES, TPM2_PT_FAMILY_INDICATOR, 1)
        .unwrap();
    let TpmuCapabilities::TpmProperties(p) = c else {
        panic!()
    };
    assert_eq!(p[0].value.to_be_bytes(), *b"2.0\0");
    assert_eq!(e.get_random([None; 3], 16).unwrap().len(), 16);
    assert_eq!(
        e.startup(TPM2_SU_CLEAR).unwrap_err(),
        Tss2Rc(TPM2_RC_INITIALIZE)
    );
}

/// Seals and unseals with a policy that wants the authValue, with parameter encryption by a salted session.
fn seal_with(rsa: bool) {
    let e = esys();
    let password = PASSWORD();
    let owner = Tr::permanent(TPM2_RH_OWNER);
    let none = [None; 3];
    let sensitive = TpmsSensitiveCreate::default();
    let (primary, _) = e
        .create_primary(
            &owner,
            [Some(&password), None, None],
            &sensitive,
            &srk_template(rsa),
        )
        .unwrap();
    let crypt = e
        .start_auth_session(
            Some(&primary),
            None,
            none,
            TPM2_SE_HMAC,
            TpmtSymDef::AES_128_CFB,
            TPM2_ALG_SHA256,
        )
        .unwrap();
    let flags = TPMA_SESSION_DECRYPT | TPMA_SESSION_ENCRYPT | TPMA_SESSION_CONTINUESESSION;
    crypt.set_session_attributes(flags, flags).unwrap();
    assert_eq!(
        e.get_random([Some(&crypt), None, None], 32).unwrap().len(),
        32
    );

    let policy = |kind, crypt| {
        let p = e
            .start_auth_session(
                Some(&primary),
                None,
                [crypt, None, None],
                kind,
                TpmtSymDef::AES_128_CFB,
                TPM2_ALG_SHA256,
            )
            .unwrap();
        e.policy_auth_value(&p, none).unwrap();
        p
    };
    let trial = policy(TPM2_SE_TRIAL, None);
    let digest = e
        .policy_get_digest(&trial, [Some(&crypt), None, None])
        .unwrap();
    e.flush_context(&trial).unwrap();

    let template = TpmtPublic {
        name_alg: TPM2_ALG_SHA256,
        object_attributes: TPMA_OBJECT_FIXEDTPM | TPMA_OBJECT_FIXEDPARENT,
        auth_policy: digest,
        parameters: TpmuPublicParms::KeyedHash {
            scheme: TpmtScheme::NULL,
        },
        unique: TpmuPublicId::KeyedHash(Vec::new()),
    };
    let sensitive = TpmsSensitiveCreate {
        user_auth: b"pin".to_vec(),
        data: b"the secret".to_vec(),
    };
    let (private, public) = e
        .create(&primary, [Some(&crypt), None, None], &sensitive, &template)
        .unwrap();
    let item = e
        .load(&primary, [Some(&crypt), None, None], &private, &public)
        .unwrap();

    let session = policy(TPM2_SE_POLICY, Some(&crypt));
    item.set_auth(b"wrong");
    let error = e
        .unseal(&item, [Some(&session), Some(&crypt), None])
        .unwrap_err();
    assert_eq!(error.without_position(), TPM2_RC_AUTH_FAIL);
    e.flush_context(&session).unwrap();
    item.set_auth(b"pin\0");
    let session = policy(TPM2_SE_POLICY, None);
    assert_eq!(
        &*e.unseal(&item, [Some(&session), Some(&crypt), None])
            .unwrap(),
        b"the secret"
    );

    // One session for the authorization and both directions of encryption.
    session.set_session_attributes(flags, flags).unwrap();
    e.policy_auth_value(&session, none).unwrap();
    assert_eq!(
        &*e.unseal(&item, [Some(&session), None, None]).unwrap(),
        b"the secret"
    );

    let context = e.context_save(&item).unwrap();
    e.flush_context(&item).unwrap();
    let item = e.context_load(&context).unwrap();
    assert_eq!(
        item.name(),
        calculate_name(TPM2_ALG_SHA256, &public).unwrap()
    );
    for t in [&item, &primary, &session, &crypt] {
        e.flush_context(t).unwrap();
    }
}

#[test]
#[ignore = "needs a TPM"]
fn seal_ecc() {
    seal_with(false);
}

#[test]
#[ignore = "needs a TPM"]
fn seal_rsa() {
    seal_with(true);
}

#[test]
#[ignore = "needs a TPM"]
fn nv_and_persistent() {
    let e = esys();
    let password = PASSWORD();
    let owner = Tr::permanent(TPM2_RH_OWNER);
    let session = e
        .start_auth_session(
            None,
            Some(&owner),
            [None; 3],
            TPM2_SE_HMAC,
            TpmtSymDef::AES_128_CFB,
            TPM2_ALG_SHA256,
        )
        .unwrap();
    // A session that authorizes nothing is refused unless it has another purpose.
    session
        .set_session_attributes(TPMA_SESSION_ENCRYPT, TPMA_SESSION_ENCRYPT)
        .unwrap();
    let public = TpmsNvPublic {
        nv_index: 0x0180_1234,
        name_alg: TPM2_ALG_SHA256,
        attributes: TPMA_NV_OWNERWRITE | TPMA_NV_OWNERREAD | TPMA_NV_AUTHREAD | TPMA_NV_AUTHWRITE,
        auth_policy: Vec::new(),
        data_size: 5,
    };
    let owner_session = [Some(&session), None, None];
    let index = e
        .nv_define_space(&owner, owner_session, b"x", &public)
        .unwrap();
    // The authValue of the index is part of the HMAC here, since the session is bound to another entity.
    e.nv_write(&index, &index, owner_session, b"12345", 0)
        .unwrap();
    assert_eq!(
        e.nv_read(&index, &index, [Some(&password), None, None], 5, 0)
            .unwrap(),
        b"12345"
    );
    let again = e
        .tr_from_tpm_public(public.nv_index, owner_session)
        .unwrap();
    assert_eq!(again.name(), index.name());
    assert_eq!(
        Tr::deserialize(&again.serialize().unwrap()).unwrap().name(),
        index.name()
    );
    assert_eq!(
        e.nv_read(&owner, &again, owner_session, 2, 1).unwrap(),
        b"23"
    );
    e.nv_undefine_space(&owner, &again, owner_session).unwrap();

    let auth = [Some(&password), None, None];
    let (primary, _) = e
        .create_primary(
            &owner,
            auth,
            &TpmsSensitiveCreate::default(),
            &srk_template(false),
        )
        .unwrap();
    let persistent = e
        .evict_control(&owner, &primary, auth, 0x8100_0042)
        .unwrap();
    e.flush_context(&primary).unwrap();
    let read = e.tr_from_tpm_public(0x8100_0042, owner_session).unwrap();
    assert_eq!(read.name(), persistent.name());
    e.evict_control(&owner, &read, auth, 0x8100_0042).unwrap();
    e.flush_context(&session).unwrap();
}
