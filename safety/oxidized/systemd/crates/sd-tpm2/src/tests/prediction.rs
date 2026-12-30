use sd_varlink::json::{FormatFlags, format};

use super::*;
use crate::tss::esys::Tr;
use crate::tss::hash::hash;

const SHA256: TPM2_ALG_ID = TPM2_ALG_SHA256;

fn result(sha256: &[u8]) -> Tpm2PCRPredictionResult {
    let mut r = Tpm2PCRPredictionResult::default();
    r.hash[tpm2_hash_algorithm_index(SHA256).unwrap()] = sha256.to_vec();
    r
}

fn prediction(pcrs: &[(u32, &[&[u8]])]) -> Tpm2PCRPrediction {
    let mut p = Tpm2PCRPrediction::default();
    for (pcr, values) in pcrs {
        p.pcrs |= 1 << pcr;
        p.results[*pcr as usize].extend(values.iter().map(|v| result(v)));
    }
    p
}

#[test]
fn json_and_back() {
    let p = prediction(&[(4, &[&[1; 32], &[2; 32]]), (11, &[&[3; 32]]), (13, &[])]);
    let v = tpm2_pcr_prediction_to_json(&p, SHA256).unwrap();
    assert_eq!(
        format(&v, FormatFlags::empty()).unwrap(),
        format!(
            r#"[{{"pcr":4,"values":["{}","{}"]}},{{"pcr":11,"values":["{}"]}}]"#,
            "01".repeat(32),
            "02".repeat(32),
            "03".repeat(32)
        )
    );
    assert_eq!(
        tpm2_pcr_prediction_to_json(&p, TPM2_ALG_SHA1).unwrap(),
        json::json!([])
    );

    let mut q = Tpm2PCRPrediction::default();
    tpm2_pcr_prediction_from_json(&mut q, SHA256, &v).unwrap();
    // PCR 13 has no values, so nothing of it is left.
    assert_eq!(q.pcrs, 1 << 4 | 1 << 11);
    assert!(!tpm2_pcr_prediction_equal(&p, &q, SHA256));
    q.pcrs |= 1 << 13;
    assert!(tpm2_pcr_prediction_equal(&p, &q, SHA256));

    for bad in [
        "{}",
        "[{}]",
        r#"[{"pcr":24,"values":[]}]"#,
        r#"[{"pcr":1}]"#,
        r#"[{"pcr":1,"values":{}}]"#,
    ] {
        let v = json::parse(bad, json::ParseFlags::empty()).unwrap();
        assert_eq!(
            tpm2_pcr_prediction_from_json(&mut q, SHA256, &v),
            Err(Errno::EBADMSG),
            "{bad}"
        );
    }
    for bad in [
        r#"[{"pcr":1,"values":[""]}]"#,
        r#"[{"pcr":1,"values":[7]}]"#,
        r#"[{"pcr":1,"values":["xy"]}]"#,
    ] {
        let v = json::parse(bad, json::ParseFlags::empty()).unwrap();
        assert_eq!(
            tpm2_pcr_prediction_from_json(&mut q, SHA256, &v),
            Err(Errno::EINVAL),
            "{bad}"
        );
    }
}

#[test]
fn equality_ignores_order_and_other_banks() {
    let mut a = prediction(&[(4, &[&[1; 32], &[2; 32]])]);
    let b = prediction(&[(4, &[&[2; 32], &[1; 32]])]);
    assert!(tpm2_pcr_prediction_equal(&a, &b, SHA256));
    let mut more = result(&[1; 32]);
    more.hash[0] = vec![7; 20];
    a.results[4].insert(more);
    assert!(tpm2_pcr_prediction_equal(&a, &b, SHA256));
    assert!(!tpm2_pcr_prediction_equal(&a, &b, TPM2_ALG_SHA1));
    assert!(!tpm2_pcr_prediction_equal(
        &a,
        &prediction(&[(4, &[&[1; 32]])]),
        SHA256
    ));
    assert!(!tpm2_pcr_prediction_equal(&a, &b, TPM2_ALG_NULL));
}

#[test]
fn super_pcr_limits() {
    let values: Vec<[u8; 32]> = (0..9).map(|i| [i; 32]).collect();
    let values: Vec<&[u8]> = values.iter().map(|v| &v[..]).collect();
    let mut digest = vec![0; 32];
    let too_many = prediction(&[(4, &values)]);
    assert_eq!(
        tpm2_calculate_policy_super_pcr(&too_many, SHA256, &mut digest),
        Err(Errno::E2BIG)
    );
    // Without PCRs there is no policy.
    tpm2_calculate_policy_super_pcr(&Tpm2PCRPrediction::default(), SHA256, &mut digest).unwrap();
    assert_eq!(digest, [0; 32]);
}

/// What we calculate is what the TPM arrives at, with PCRs that have one value and others that have several.
#[test]
#[ignore = "needs a TPM"]
fn super_pcr() {
    let device = std::env::var("SYSTEMD_TPM2_DEVICE_TEST").expect("no TPM to test with");
    let c = tpm2_context_new(Some(&device)).unwrap();
    let extend = |pcr| {
        let digest = TpmtHa {
            hash_alg: SHA256,
            digest: vec![9; 32],
        };
        c.esys()
            .pcr_extend(pcr, [Some(&Tr::password()), None, None], &[digest])
            .unwrap();
    };
    for pcr in [0, 4, 7, 11, 16] {
        extend(pcr);
    }

    let read = |pcr: u32| {
        let selection = tpm2_tpml_pcr_selection_from_mask(1 << pcr, SHA256);
        tpm2_pcr_read(&c, &selection).unwrap().remove(0).value
    };
    let now = [0, 4, 7, 11, 16].map(read);
    let next = |v: &[u8]| hash(SHA256, &[v, &[9; 32]]).unwrap();
    let p = prediction(&[
        (0, &[&now[0]]),
        (4, &[&now[1], &next(&now[1]), &[5; 32]]),
        (7, &[&now[2]]),
        (11, &[&[6; 32], &now[3]]),
        (16, &[&now[4], &next(&now[4])]),
    ]);
    let mut digest = vec![0; 32];
    tpm2_calculate_policy_super_pcr(&p, SHA256, &mut digest).unwrap();

    let submit = |p: &Tpm2PCRPrediction| {
        let session = tpm2_make_policy_session(&c, None, None).unwrap();
        tpm2_policy_super_pcr(&c, &session, p, SHA256)
            .map(|()| tpm2_get_policy_digest(&c, &session).unwrap())
    };
    assert_eq!(submit(&p).unwrap(), digest);

    extend(16);
    assert_eq!(submit(&p).unwrap(), digest);
    extend(16);
    assert_eq!(submit(&p), Err(Errno::ENOANO));
    assert_eq!(submit(&prediction(&[(4, &[])])), Err(Errno::EBADMSG));
}
