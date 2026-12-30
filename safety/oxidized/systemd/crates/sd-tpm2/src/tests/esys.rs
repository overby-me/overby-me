//! Those that are ignored need a TPM that nobody else uses, a swtpm: it is run with `--ignored`, and its device string in
//! $SYSTEMD_TPM2_DEVICE_TEST.

use std::rc::Rc;

use super::*;
use crate::tss::tcti;

/// Gives these answers, and keeps the commands.
struct Fake(Vec<Vec<u8>>, Rc<RefCell<Vec<Vec<u8>>>>);

impl Tcti for Fake {
    fn transceive(&mut self, command: &[u8]) -> Result<Vec<u8>> {
        let mut commands = self.1.borrow_mut();
        commands.push(command.to_vec());
        Ok(self.0[(commands.len() - 1).min(self.0.len() - 1)].clone())
    }
}

fn fake(answers: &[(TPM2_RC, &[u8])]) -> (Esys, Rc<RefCell<Vec<Vec<u8>>>>) {
    let answer = |(rc, body): &(TPM2_RC, &[u8])| {
        let mut out = TPM2_ST_NO_SESSIONS.to_be_bytes().to_vec();
        put_u32(&mut out, 10 + body.len() as u32);
        put_u32(&mut out, *rc);
        out.extend(*body);
        out
    };
    let commands = Rc::default();
    let fake = Fake(answers.iter().map(answer).collect(), Rc::clone(&commands));
    (Esys::new(Box::new(fake)), commands)
}

/// `esys-resubmissions.c` of tpm2-tss
#[test]
fn busy() {
    for rc in [TPM2_RC_YIELDED, TPM2_RC_RETRY, TPM2_RC_TESTING] {
        let (e, commands) = fake(&[(rc, &[])]);
        assert_eq!(e.startup(TPM2_SU_CLEAR), Err(Tss2Rc(rc)));
        let commands = commands.borrow();
        assert_eq!(commands.len(), 5);
        assert!(commands.iter().all(|c| *c == commands[0]));
    }
    let (e, commands) = fake(&[(TPM2_RC_YIELDED, &[]), (0, &[])]);
    assert_eq!(e.startup(TPM2_SU_CLEAR), Ok(()));
    assert_eq!(commands.borrow().len(), 2);
}

/// `esys-create-session-auth-long.int.c`: the TPM refuses an authValue that is longer than the digests of the object.
#[test]
fn long_auth_value() {
    let long: Vec<u8> = (0..33).collect();
    let digest = hash(TPM2_ALG_SHA256, &[&long]).unwrap();
    let key = Tr::new(1, Vec::new(), Resource::Key(srk_template(false)));
    key.set_auth(&long);
    assert_eq!(**key.auth.borrow(), digest);
    key.set_auth(&[&long[..32], &[0, 0]].concat());
    assert_eq!(**key.auth.borrow(), long[..32]);
    // A hierarchy has no algorithm, and may have another one than SHA-256.
    let owner = Tr::permanent(TPM2_RH_OWNER);
    owner.set_auth(&long);
    assert_eq!(**owner.auth.borrow(), long);

    let sensitive = TpmsSensitiveCreate {
        user_auth: long.into(),
        data: vec![7].into(),
    };
    let p = Esys::create_parameters(&sensitive, &srk_template(false));
    let expected = [&[0, 37, 0, 32][..], &digest, &[0, 1, 7]].concat();
    assert_eq!(p[..expected.len()], expected);
}

/// `esys-create-session-null-bind-no-tpm-key.int.c`: the TPM calculates no key for a session that is bound to nothing.
#[test]
fn session_bound_to_nothing() {
    let answer = [&[2, 0, 0, 0, 0, 32][..], &[9; 32]].concat();
    let key = |bind: TPM2_HANDLE| {
        let (e, _) = fake(&[(0, &answer)]);
        let bind = Tr::permanent(bind);
        let tr = e.start_auth_session(
            None,
            Some(&bind),
            [None; 3],
            TPM2_SE_HMAC,
            TpmtSymDef::NULL,
            TPM2_ALG_SHA256,
        );
        let session = tr.unwrap().session().unwrap().clone();
        (session.session_key.len(), session.bound_entity.is_some())
    };
    assert_eq!(key(TPM2_RH_NULL), (0, false));
    assert_eq!(key(TPM2_RH_OWNER), (32, true));
}

/// An answer with sessions to a command without, as the test in `tests/forged_answers.rs` has it.
#[test]
fn sessions_that_nobody_asked_for() {
    let answer = |tag: TPM2_ST| {
        let mut out = tag.to_be_bytes().to_vec();
        put_u32(&mut out, 10);
        put_u32(&mut out, 0);
        Esys::new(Box::new(Fake(vec![out], Rc::default())))
    };
    let clear = TPM2_SU_CLEAR;
    assert_eq!(answer(TPM2_ST_NO_SESSIONS).startup(clear), Ok(()));
    let malformed = Err(Tss2Rc::ESYS_MALFORMED_RESPONSE);
    assert_eq!(answer(TPM2_ST_SESSIONS).startup(clear), malformed);
    // That of a TPM 1.2
    let malformed = Err(Tss2Rc::SYS_MALFORMED_RESPONSE);
    assert_eq!(answer(0xc4).startup(clear), malformed);
}

/// `iesys_check_sequence_async()` of tpm2-tss
#[test]
fn nothing_is_sent_after_a_made_up_answer() {
    let clear = TPM2_SU_CLEAR;
    let unusable = Err(Tss2Rc::ESYS_BAD_SEQUENCE);

    // A TPM may say no as often as it wants.
    let (e, commands) = fake(&[(TPM2_RC_FAILURE, &[])]);
    for _ in 0..2 {
        assert_eq!(e.startup(clear), Err(Tss2Rc(TPM2_RC_FAILURE)));
    }
    assert_eq!(commands.borrow().len(), 2);

    // A code that no TPM has
    let made_up = Tss2Rc::ESYS_GENERAL_FAILURE;
    let (e, commands) = fake(&[(made_up.0, &[]), (0, &[])]);
    assert_eq!(e.startup(clear), Err(made_up));
    assert_eq!(e.startup(clear), unusable);
    assert_eq!(commands.borrow().len(), 1);

    // Nine random bytes that are not there
    let (e, commands) = fake(&[(0, &[0, 9])]);
    let insufficient = Err(Tss2Rc::MU_INSUFFICIENT_BUFFER);
    assert_eq!(e.get_random([None; 3], 9), insufficient);
    assert_eq!(e.startup(clear), unusable);
    assert_eq!(commands.borrow().len(), 1);
}

/// `Esys_TR_FromTPMPublic()` of tpm2-tss: the object behind a persistent handle is another one than before.
#[test]
fn names_do_not_change() {
    const SRK: TPM2_HANDLE = 0x8100_0001;
    let name = |key: &TpmtPublic| calculate_name(key.name_alg, key).unwrap();
    let answer = |key: &TpmtPublic| {
        let mut out = marshal_2b(key);
        put_2b(&mut out, &name(key));
        put_2b(&mut out, &[]);
        out
    };
    let [first, second] = [false, true].map(srk_template);
    let (first_answer, second_answer) = (answer(&first), answer(&second));

    let (e, _) = fake(&[(0, &first_answer), (0, &first_answer), (0, &second_answer)]);
    let read = |e: &Esys| e.tr_from_tpm_public(SRK, [None; 3]).map(|tr| tr.name());
    assert_eq!(read(&e), Ok(name(&first)));
    assert_eq!(read(&e), Ok(name(&first)));
    let changed = Err(Tss2Rc::ESYS_GENERAL_FAILURE);
    assert_eq!(read(&e), changed);

    // Known from making it persistent, or from a file
    let (e, _) = fake(&[(0, &second_answer)]);
    e.remember_name(&Tr::new(SRK, name(&first), Resource::Key(first)));
    assert_eq!(read(&e), changed);
}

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
        user_auth: b"pin".to_vec().into(),
        data: b"the secret".to_vec().into(),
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
