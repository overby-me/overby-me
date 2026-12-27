//! `src/test/test-tpm2.c`, what is about sealing. All of it needs a TPM.

use super::*;

fn context() -> Tpm2Context {
    tpm2_context_new(Some(
        &std::env::var("SYSTEMD_TPM2_DEVICE_TEST").expect("no TPM to test with"),
    ))
    .unwrap()
}

fn seal_unseal_for_handle(c: &Tpm2Context, handle: TPM2_HANDLE) {
    let sealed = tpm2_seal(c, handle, &[vec![0; 32]], None).unwrap();
    let p = Tpm2UnsealParameters {
        blobs: &sealed.blobs,
        srk: &sealed.srk,
        ..Default::default()
    };
    assert_eq!(tpm2_unseal(c, &p).unwrap(), sealed.secret);
}

fn primaries(c: &Tpm2Context) -> Vec<(TpmtPublic, Tpm2Handle)> {
    [TPM2_ALG_RSA, TPM2_ALG_ECC]
        .map(|alg| {
            let template = tpm2_get_srk_template(alg).unwrap();
            tpm2_create_primary(c, None, TPM2_RH_OWNER, &template, None).unwrap()
        })
        .into()
}

#[test]
#[ignore = "needs a TPM"]
fn seal_and_unseal() {
    let c = context();
    seal_unseal_for_handle(&c, 0);
    seal_unseal_for_handle(&c, TPM2_SRK_HANDLE);
    for (_, handle) in primaries(&c) {
        seal_unseal_for_handle(&c, tpm2_index_from_handle(&c, &handle).unwrap());
    }
    assert_eq!(
        tpm2_seal(&c, 0x8100_4242, &[], None).unwrap_err(),
        Errno::ENOENT
    );
    assert_eq!(
        tpm2_seal(&c, TPM2_RH_OWNER, &[], None).unwrap_err(),
        Errno::EINVAL
    );
}

fn calculate_seal_and_unseal(
    c: &Tpm2Context,
    parent_index: TPM2_HANDLE,
    parent_public: &TpmtPublic,
) {
    let secret = format!("The classified documents are in room {parent_index:x}\0");
    let secret = Some(secret.as_bytes());
    let (kept, blob, srk) =
        tpm2_calculate_seal(parent_index, parent_public, None, secret, None, None).unwrap();
    assert_eq!(Some(&*kept), secret);
    let blobs = [blob];
    let p = Tpm2UnsealParameters {
        blobs: &blobs,
        srk: &srk,
        ..Default::default()
    };
    assert_eq!(tpm2_unseal(c, &p).unwrap(), kept);
}

#[test]
#[ignore = "needs a TPM"]
fn calculate_seal() {
    let c = context();
    let (_, srk) = tpm2_get_or_create_srk(&c, None).unwrap();
    calculate_seal_and_unseal(&c, TPM2_SRK_HANDLE, &srk.public);
    for (public, handle) in primaries(&c) {
        calculate_seal_and_unseal(&c, tpm2_index_from_handle(&c, &handle).unwrap(), &public);
    }
}

/// The policy with PCRs and a PIN, for what the TPM sealed and for what we did. A wrong PIN is not tried: after three of them the
/// TPM would refuse the other tests too.
#[test]
#[ignore = "needs a TPM"]
fn pcrs_and_pin() {
    let c = context();
    let mask = 1 << 7 | 1 << 16;
    let selection = tpm2_tpml_pcr_selection_from_mask(mask, TPM2_ALG_SHA256);
    let values = tpm2_pcr_read(&c, &selection).unwrap();
    let (_, srk) = tpm2_get_or_create_srk(&c, None).unwrap();

    for pin in [None, Some("1234")] {
        let mut policy = vec![0; 32];
        tpm2_calculate_sealing_policy(&values, None, None, pin.is_some(), None, &mut policy)
            .unwrap();
        let hashes = [policy.clone()];
        let by_tpm = tpm2_seal(&c, 0, &hashes, pin).unwrap();
        let legacy = tpm2_seal_legacy(&c, &hashes, pin).unwrap();
        assert!(legacy.srk.is_empty());
        let (secret, blob, parent) =
            tpm2_calculate_seal(0, &srk.public, None, None, Some(&policy), pin).unwrap();
        let by_us = Tpm2Sealed {
            secret,
            blobs: vec![blob],
            primary_alg: 0,
            srk: parent,
        };

        for sealed in [&by_tpm, &legacy, &by_us] {
            let p = Tpm2UnsealParameters {
                hash_pcr_mask: mask,
                pcr_bank: TPM2_ALG_SHA256,
                pin,
                primary_alg: sealed.primary_alg,
                blobs: &sealed.blobs,
                known_policy_hash: &hashes,
                srk: &sealed.srk,
                ..Default::default()
            };
            assert_eq!(tpm2_unseal(&c, &p).unwrap(), sealed.secret);
            let fewer = Tpm2UnsealParameters {
                hash_pcr_mask: 1 << 7,
                ..p
            };
            assert_eq!(tpm2_unseal(&c, &fewer).unwrap_err(), Errno::EPERM);
            // If the policy hash is not known it is the TPM that refuses.
            let unknown = Tpm2UnsealParameters {
                known_policy_hash: &[],
                ..fewer
            };
            assert_eq!(
                tpm2_unseal(&c, &unknown).unwrap_err(),
                Errno::ENOTRECOVERABLE
            );
        }
    }
}

#[test]
#[ignore = "needs a TPM"]
fn serialized_parent() {
    let c = context();
    let (_, srk) = tpm2_get_or_create_srk(&c, None).unwrap();
    let serialized = tpm2_serialize(&c, &srk.handle).unwrap();
    assert_eq!(
        tpm2_calculate_serialize(TPM2_SRK_HANDLE, &srk.name, &srk.public).unwrap(),
        serialized
    );
    let again = tpm2_deserialize(&c, &serialized).unwrap().unwrap();
    assert_eq!(tpm2_get_name(&c, &again).unwrap(), srk.name);
    assert!(tpm2_deserialize(&c, &[]).unwrap().is_none());
}

#[test]
fn blobs() {
    let public = TpmtPublic {
        name_alg: TPM2_ALG_SHA256,
        object_attributes: 0,
        auth_policy: vec![1; 32],
        parameters: TpmuPublicParms::KeyedHash {
            scheme: TpmtScheme::NULL,
        },
        unique: TpmuPublicId::KeyedHash(vec![2; 32]),
    };
    for seed in [vec![], vec![3; 68]] {
        let blob = tpm2_marshal_blob(&public, &[4; 5], &seed);
        assert_eq!(
            tpm2_unmarshal_blob(&blob).unwrap(),
            (public.clone(), vec![4; 5], seed)
        );
        assert_eq!(
            tpm2_unmarshal_blob(&blob[..blob.len() - 1]).unwrap_err(),
            Errno::ENOTRECOVERABLE
        );
    }
}
