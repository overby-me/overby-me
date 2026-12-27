//! `src/test/test-tpm2.c`, what is about policies.

use super::*;
use sd_basic::hexdecoct::unhexmem;

fn hex(s: &str) -> Vec<u8> {
    unhexmem(s).unwrap()
}

fn primary_template(parameters: TpmuPublicParms, unique: TpmuPublicId) -> TpmtPublic {
    TpmtPublic {
        name_alg: TPM2_ALG_SHA256,
        object_attributes: TPMA_OBJECT_RESTRICTED
            | TPMA_OBJECT_DECRYPT
            | TPMA_OBJECT_FIXEDTPM
            | TPMA_OBJECT_FIXEDPARENT
            | TPMA_OBJECT_SENSITIVEDATAORIGIN
            | TPMA_OBJECT_USERWITHAUTH,
        auth_policy: Vec::new(),
        parameters,
        unique,
    }
}

fn rsa_public(n: &str) -> TpmtPublic {
    let parameters = TpmuPublicParms::Rsa {
        symmetric: TpmtSymDef::AES_128_CFB,
        scheme: TpmtScheme::NULL,
        key_bits: 2048,
        exponent: 0,
    };
    primary_template(parameters, TpmuPublicId::Rsa(hex(n)))
}

fn ecc_public(curve_id: TPM2_ECC_CURVE, x: &str, y: &str) -> TpmtPublic {
    let parameters = TpmuPublicParms::Ecc {
        symmetric: TpmtSymDef::AES_128_CFB,
        scheme: TpmtScheme::NULL,
        curve_id,
        kdf: TpmtScheme::NULL,
    };
    primary_template(
        parameters,
        TpmuPublicId::Ecc(TpmsEccPoint {
            x: hex(x),
            y: hex(y),
        }),
    )
}

const RSA_N: &str = "9ec7341c52093ac40a1965a5df10432513c539adcf905e30577ab6ebc88ffe53cd08cef12ed9bec6125432f4fada3629b8b96d31b8f507aa35029188fe396da823fcb236027f7fbb01b0da3d87be7f999390449ced604bdf7e26c48657cc0671000f1147da195c3861c96642e54427cb7a11572e07567ec3fd6316978abc4bd92b27bb0a0e4958e599804eeb41d682b3b7fc1f960209f80a4fb8a1b64abfd96bf5d554e73cdd6ad1c8becb4fcf5e8f0c3e621d210e5e2f308f6520ad9a966779231b99f06c5989e5a23a9415c8808ab89ce81117632e2f8461cd4428bded40979236aeadafe8de3f51660a45e1dbc87694e6a36360201cca3ff9e7263e712727";

#[test]
fn calculate_pubkey_name() {
    let name = tpm2_calculate_pubkey_name(&rsa_public(RSA_N)).unwrap();
    assert_eq!(
        name,
        hex("000be78f74a470dd92e979ca067cdb2293a35f075e8560b436bd2ccea5da21486a07")
    );
    let ecc = ecc_public(
        TPM2_ECC_NIST_P256,
        "238e02ee4fd5598add6b502429f1815418515e4b0d6551c8e816b38cb15451d1",
        "70c2d491769775ec43ccd5a571c429233e9d30cf0f486c2e01acd6cb32ba93b6",
    );
    let name = tpm2_calculate_pubkey_name(&ecc).unwrap();
    assert_eq!(
        name,
        hex("000b302787187ba19c82011c987bd2dcdbb652b3a543ccc5cb0b49c33d4caae604a6")
    );
}

#[test]
fn calculate_policy_auth_value() {
    let mut d = vec![0; 32];
    tpm2_calculate_policy_auth_value(&mut d).unwrap();
    assert_eq!(
        d,
        hex("8fcd2169ab92694e0c633f1ab772842b8241bbc20288981fc7ac1eddc1fddb0e")
    );
    tpm2_calculate_policy_auth_value(&mut d).unwrap();
    assert_eq!(
        d,
        hex("759ebd5ed65100e0b4aa2d04b4b789c2672d92ecc9cdda4b5fa16a303132e008")
    );
}

#[test]
fn calculate_policy_nv_written() {
    let mut d = vec![0; 32];
    tpm2_calculate_policy_nv_written(false, &mut d).unwrap();
    assert_eq!(
        d,
        hex("3c326323670e28ad37bd57f63b4cc34d26ab205ef22f275c58d47fab2485466e")
    );
    tpm2_calculate_policy_nv_written(true, &mut d).unwrap();
    assert_eq!(
        d,
        hex("af595f3b5b4930da0d29921745c970bea2d8e6cdb9aa7cc40ce4916d0dc185fa")
    );
}

#[test]
fn calculate_policy_authorize() {
    let ecc = ecc_public(
        TPM2_ECC_NIST_P256,
        "423a89da6f0998f510489ab9682706e762031ef8f9faef2a185eff67065a187e",
        "996f73291670cef9e303d6cd9fa19ddf2c9c1fb1e283324ca9acca07c405c8d0",
    );
    for (public, expected) in [
        (
            rsa_public(RSA_N),
            "95213a3784eaab04f427bc7e8851c2f1df0903be8e42428ec25dcefd907baff1",
        ),
        (
            ecc,
            "2a5b705e83f949c27ac4d2e79e54fb5fb0a60f0b37bbd54a0ee1022ba00d3628",
        ),
    ] {
        let mut d = vec![0; 32];
        for _ in 0..2 {
            tpm2_calculate_policy_authorize(&public, None, &mut d).unwrap();
            assert_eq!(d, hex(expected));
        }
    }
}

#[test]
fn make_policy_authorize_tbs_data() {
    let d = hex("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef");
    assert_eq!(tpm2_make_policy_authorize_tbs_data(&d, None).unwrap(), d);
    assert_eq!(
        tpm2_make_policy_authorize_tbs_data(&d, Some("")).unwrap(),
        d
    );
    let tbs = tpm2_make_policy_authorize_tbs_data(&d, Some("initrd")).unwrap();
    assert_eq!(tbs[..32], d);
    assert_eq!(tbs[32..], hash(TPM2_ALG_SHA256, &[b"initrd"]).unwrap());
}

#[test]
fn calculate_policy_pcr() {
    const DIGESTS: [&str; 16] = [
        "2124793cbbe60c3a8637d3b84a5d054e87c351e1469a285acc04755e8b204dec",
        "bf7592f18adcfdc549fc0b94939f5069a24697f9cff4a0dca29014767b97559d",
        "4b00cff9dee3a364979b2dc241b34568a8ad49fcf2713df259e47dff8875feed",
        "3d458cfe55cc03ea1f443f1562beec8df51c75e14a9fcf9a7234a13f198e7969",
        "368f85b3013041dfe203faaa364f00b07c5da7b1e5f1dbf2efb06fa6b9bd92de",
        "c97c40369691c8e4aa78fb3a52655cd193b780a838b8e23f5f476576919db5e5",
        "3d458cfe55cc03ea1f443f1562beec8df51c75e14a9fcf9a7234a13f198e7969",
        "aa1154c9e0a774854ccbed4c8ce7e9b906b3d700a1a8db1772d0341a62dbe51b",
        "cfde439a2c06af3479ca6bdc60429b90553d65300c5cfcc40004a08c6b5ad81a",
        "9c2bac22ef5ec84fcdb71c3ebf776cba1247e5da980e5ee08e45666a2edf0b8b",
        "9885873f4d7348199ad286f8f2476d4f866940950f6f9fb9f945ed352dbdcbd2",
        "42400ab950d21aa79d12cc4fdef67d1087a39ad64900619831c0974dbae54e44",
        "767d064382e56ca1ad3bdcc6bc596112e6c2008b593d3570d24c2bfa64c4628c",
        "30c16133175959408c9745d8dafadef5daf4b39cb2be04df0d60089bd46d3cc4",
        "e3991b7ddd47be7e92726a832d6874c5349b52b789fa0db8b558c69fea29574e",
        "852dae3ecb992bdeb13d6002fefeeffdd90feca8b378d56681ef2c885d0e5137",
    ];
    let values = |pcrs: &[u32]| -> Vec<Tpm2PCRValue> {
        let value = |i: &u32| Tpm2PCRValue {
            index: *i,
            hash: TPM2_ALG_SHA256,
            value: hex(DIGESTS[*i as usize]),
        };
        pcrs.iter().map(value).collect()
    };
    let all: Vec<u32> = (0..16).collect();
    for (pcrs, first, second) in [
        (
            &[4, 7, 8][..],
            "76532a0e16f7e6bf6b02918c11f75d99d729fab0cc81d0df2c4284a2c4fe6e05",
            "97e64bcabb64c1fa4b726528644926c8029f5b4458b0575c98c04fe225629a0b",
        ),
        (
            &all,
            "22be4f1674f792d6345cea9427701068f0e8d9f42755dcc0e927e545a68f9c13",
            "7481fd1b116078eb3ac2456e4ad542c9b46b9b8eb891335771ca8e7c8f8e4415",
        ),
    ] {
        let mut d = vec![0; 32];
        tpm2_calculate_policy_pcr(&values(pcrs), &mut d).unwrap();
        assert_eq!(d, hex(first));
        tpm2_calculate_policy_pcr(&values(pcrs), &mut d).unwrap();
        assert_eq!(d, hex(second));
    }
}

fn context() -> Tpm2Context {
    tpm2_context_new(Some(
        &std::env::var("SYSTEMD_TPM2_DEVICE_TEST").expect("no TPM to test with"),
    ))
    .unwrap()
}

#[test]
#[ignore = "needs a TPM"]
fn policy_secret() {
    let c = context();
    for (handle, policy_ref, expected) in [
        (
            TPM2_RH_ENDORSEMENT,
            None,
            "837197674484b3f81a90cc8d46a5d724fd52d76e06520b64f2a1da1b331469aa",
        ),
        (
            TPM2_RH_OWNER,
            Some(b"foo".as_slice()),
            "62fd94980db2a746545cab626e9df21a1d0f00472f637d4bf567026e40a6ebed",
        ),
    ] {
        let session = tpm2_make_policy_session(&c, None, None).unwrap();
        let digest = tpm2_policy_secret(
            &c,
            None,
            &session,
            &Tpm2Handle::permanent(handle),
            policy_ref,
        )
        .unwrap();
        assert_eq!(digest, hex(expected));
    }
}

/// What the TPM calculates for a policy is what we calculate.
#[test]
#[ignore = "needs a TPM"]
fn calculated_policies_match() {
    let c = context();
    let session = tpm2_make_policy_session(&c, None, None).unwrap();
    let mut d = vec![0; 32];

    tpm2_calculate_policy_auth_value(&mut d).unwrap();
    assert_eq!(tpm2_policy_auth_value(&c, &session).unwrap(), d);

    tpm2_calculate_policy_nv_written(true, &mut d).unwrap();
    assert_eq!(tpm2_policy_nv_written(&c, &session, true).unwrap(), d);

    let selection = tpm2_tpml_pcr_selection_from_mask(1 << 7 | 1 << 11, TPM2_ALG_SHA256);
    tpm2_calculate_policy_pcr(&tpm2_pcr_read(&c, &selection).unwrap(), &mut d).unwrap();
    assert_eq!(tpm2_policy_pcr(&c, &session, &selection).unwrap(), d);

    let branches = [vec![1; 32], d.clone(), vec![2; 32]];
    tpm2_calculate_policy_or(&branches, &mut d).unwrap();
    assert_eq!(tpm2_policy_or(&c, &session, &branches).unwrap(), d);
    assert_eq!(
        tpm2_policy_or(&c, &session, &branches).unwrap_err(),
        Errno::ENOANO
    );

    let key = tpm2_hmac_key_from_pin(&c, None, b"pin").unwrap();
    tpm2_calculate_policy_signed(&mut d, &tpm2_get_name(&c, &key).unwrap()).unwrap();
    assert_eq!(
        tpm2_policy_signed_hmac_sha256(&c, &session, &key, b"pin").unwrap(),
        d
    );
    assert_eq!(
        tpm2_policy_signed_hmac_sha256(&c, &session, &key, b"pim").unwrap_err(),
        Errno::ENOTRECOVERABLE
    );
}

#[test]
fn find_signature_by_all_criteria() {
    let v = serde_json_value();
    let selection = tpm2_tpml_pcr_selection_from_mask(1 << 11, TPM2_ALG_SHA256);
    let find = |policy_ref: Option<&str>, policy: Option<&[u8]>| {
        find_signature(&v, &selection, &[0xab], policy_ref, policy)
            .map(|s| s.as_str().unwrap_or("").to_string())
    };
    assert_eq!(find(None, Some(&[1])), Ok("QQ==".into()));
    assert_eq!(find(Some("x"), Some(&[1])), Ok("Qg==".into()));
    assert_eq!(find(None, None), Ok("QQ==".into()));
    assert_eq!(find(None, Some(&[2])), Err(Errno::ENOSTR));
    let other = tpm2_tpml_pcr_selection_from_mask(1 << 11, TPM2_ALG_SHA1);
    assert_eq!(
        find_signature(&v, &other, &[0xab], None, None),
        Err(Errno::ENOSTR)
    );
}

fn serde_json_value() -> Value {
    let text = r#"{"sha256":[
        {"pcrs":[12],"pkfp":"ab","pol":"01","sig":"Wg=="},
        {"pcrs":[11],"pkfp":"cd","pol":"01","sig":"Wg=="},
        {"pcrs":[11],"pkfp":"ab","ref":"x","pol":"01","sig":"Qg=="},
        {"pcrs":[11],"pkfp":"ab","pol":"01","sig":"QQ=="}]}"#;
    sd_varlink::json::parse(text, Default::default()).unwrap()
}
