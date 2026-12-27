//! With upstream's vectors.

use sd_basic::hexdecoct::{hexmem, unhexmem};
use sd_basic::random_util::random_bytes;
use sd_varlink::json::{FormatFlags, format};

use super::*;

const RSA_N: &str = "615fc18fec08de00721ae55823d2e2c631fe3d7cb2bd7117a40d9be3cd7623c386db5c60ebcdccca39443c1203297f91b59945544efc7977e16e202e5938a37bae31ee0b7e5249fe7f76f36c94428b3e0f0d53b730270dbb44b3c007a0b45733018f1d8feba462a5e67c7b87a5b913e4a606e105f97828732491686be253d0d7f20ad3450ae7b86fe36a7163013487c2659fe56420623241edbd1ecc9c6d2443143a4db68f6c449008e8b4fec5ad5b56598ffd22f67d317e46e4c48e693c38ee389886b1084e51cfe56408e7e8eee1ab65615d36aff585e25fb198df519b961054b6cfae85717ba387c597146f4d36e548101409a1ceddf321571d3364c968ef";
const RSA_SIG: &str = "dc3d4338b3a20f081f2204c54c0ddfd633fba8e49c2029d6612d1412e3204344fc64ee4b9ce9f4d37d0efe2637291643bbedea8e3af30f9396db7c33d02f7cf6ab8d2a668b6610092507370b9eebf4f044e248b89af6474085250d47de3cb40825f49d85a829df7915e6956bb48ad92a5765423698a13ee847c0edc1a25675bfe058c04992bc662c8734fc8a4dfc8276593cf3538e123a06e41b74ee012f7f7bca5d672cf3183d08e17eae0f9798455682902122bbbee3d76c89a851485c34611158ec1a3abfc088753896d6739758ac99548df1b53ed0552789c5a007d75917aa680f2610117479544d13ae9234f14349d37a833999a43c9db4b16c26d0fb31";
const ECC_X: &str = "6381d4a6aebcc46d5968efa80665820ed8b2ea8069e62ddfa28130f7a823620bf44e0779e2b9fe18c9f8b783800e7c2c";
const ECC_Y: &str = "473fcbe01831c3be463dcc0093a34eb8196e095671bc10e38e0c8fb3ae459c50a408dfe45142fada5fc29bee6580c51e";
const ECC_R: &str = "d9eb686422a6fb9a64a5cf9806495d7e787f11b77f5f5928680c02558a2467ec526f04a9745dc4f196248dd2198a17d4";
const ECC_S: &str = "8e9f92622c4cd4c00ae4c551feecbc4e0cc5b321e023acf6f8b67f9075ecac5c9cea3cd1b6d76055a46c20ecd080d2cf";

fn unhex(s: &str) -> Vec<u8> {
    unhexmem(s).unwrap()
}

fn text(v: Result<Value>) -> String {
    format(&v.unwrap(), FormatFlags::empty()).unwrap()
}

const ATTRIBUTES: TPMA_OBJECT = TPMA_OBJECT_FIXEDTPM
    | TPMA_OBJECT_FIXEDPARENT
    | TPMA_OBJECT_SENSITIVEDATAORIGIN
    | TPMA_OBJECT_USERWITHAUTH
    | TPMA_OBJECT_ADMINWITHPOLICY
    | TPMA_OBJECT_RESTRICTED
    | TPMA_OBJECT_SIGN_ENCRYPT;

fn rsa_public() -> TpmtPublic {
    TpmtPublic {
        name_alg: TPM2_ALG_SHA256,
        object_attributes: ATTRIBUTES,
        auth_policy: Vec::new(),
        parameters: TpmuPublicParms::Rsa {
            symmetric: TpmtSymDef::NULL,
            scheme: TpmtScheme::new(TPM2_ALG_RSAPSS, TPM2_ALG_SHA256),
            key_bits: 2048,
            exponent: 0,
        },
        unique: TpmuPublicId::Rsa(unhex(RSA_N)),
    }
}

fn ecc_public() -> TpmtPublic {
    TpmtPublic {
        name_alg: TPM2_ALG_SHA384,
        object_attributes: ATTRIBUTES,
        auth_policy: Vec::new(),
        parameters: TpmuPublicParms::Ecc {
            symmetric: TpmtSymDef::NULL,
            scheme: TpmtScheme::new(TPM2_ALG_ECDSA, TPM2_ALG_SHA384),
            curve_id: TPM2_ECC_NIST_P384,
            kdf: TpmtScheme::NULL,
        },
        unique: TpmuPublicId::Ecc(TpmsEccPoint {
            x: unhex(ECC_X),
            y: unhex(ECC_Y),
        }),
    }
}

fn rsa_signature() -> TpmtSignature {
    TpmtSignature::Rsa {
        sig_alg: TPM2_ALG_RSAPSS,
        hash: TPM2_ALG_SHA256,
        sig: unhex(RSA_SIG),
    }
}

fn ecc_signature() -> TpmtSignature {
    TpmtSignature::Ecc {
        sig_alg: TPM2_ALG_ECDSA,
        hash: TPM2_ALG_SHA384,
        signature_r: unhex(ECC_R),
        signature_s: unhex(ECC_S),
    }
}

#[test]
fn signature_to_pem() {
    assert_eq!(
        tpm2_tpmt_signature_to_pem(&rsa_signature())
            .unwrap()
            .unwrap(),
        "-----BEGIN RSA SIGNATURE-----
3D1DOLOiDwgfIgTFTA3f1jP7qOScICnWYS0UEuMgQ0T8ZO5LnOn0030O/iY3KRZD
u+3qjjrzD5OW23wz0C989quNKmaLZhAJJQc3C57r9PBE4ki4mvZHQIUlDUfePLQI
JfSdhagp33kV5pVrtIrZKldlQjaYoT7oR8DtwaJWdb/gWMBJkrxmLIc0/IpN/IJ2
WTzzU44SOgbkG3TuAS9/e8pdZyzzGD0I4X6uD5eYRVaCkCEiu77j12yJqFFIXDRh
EVjsGjq/wIh1OJbWc5dYrJlUjfG1PtBVJ4nFoAfXWReqaA8mEBF0eVRNE66SNPFD
SdN6gzmZpDydtLFsJtD7MQ==
-----END RSA SIGNATURE-----
"
    );
    assert_eq!(
        tpm2_tpmt_signature_to_pem(&ecc_signature())
            .unwrap()
            .unwrap(),
        "-----BEGIN ECDSA SIGNATURE-----
MGYCMQDZ62hkIqb7mmSlz5gGSV1+eH8Rt39fWShoDAJViiRn7FJvBKl0XcTxliSN
0hmKF9QCMQCOn5JiLEzUwArkxVH+7LxODMWzIeAjrPb4tn+QdeysXJzqPNG212BV
pGwg7NCA0s8=
-----END ECDSA SIGNATURE-----
"
    );
    assert_eq!(tpm2_tpmt_signature_to_pem(&TpmtSignature::Null), Ok(None));
}

#[test]
fn der_integers() {
    let one = |v: &[u8]| {
        let mut out = Vec::new();
        der_integer(v, &mut out);
        out
    };
    assert_eq!(one(&[]), [2, 1, 0]);
    assert_eq!(one(&[0, 0]), [2, 1, 0]);
    assert_eq!(one(&[0, 0, 0x7f]), [2, 1, 0x7f]);
    assert_eq!(one(&[0, 0x80, 1]), [2, 3, 0, 0x80, 1]);
    assert_eq!(one(&[1; 0x80])[..4], [2, 0x81, 0x80, 1]);
}

#[test]
fn public_to_pem() {
    if sd_shared::crypto_util::dlopen_libcrypto(sd_basic::log::LOG_DEBUG).is_err() {
        eprintln!("No libcrypto, skipping.");
        return;
    }
    assert_eq!(
        tpm2_tpmt_public_to_pem(&rsa_public()).unwrap(),
        "-----BEGIN PUBLIC KEY-----
MIIBITANBgkqhkiG9w0BAQEFAAOCAQ4AMIIBCQKCAQBhX8GP7AjeAHIa5Vgj0uLG
Mf49fLK9cRekDZvjzXYjw4bbXGDrzczKOUQ8EgMpf5G1mUVUTvx5d+FuIC5ZOKN7
rjHuC35SSf5/dvNslEKLPg8NU7cwJw27RLPAB6C0VzMBjx2P66RipeZ8e4eluRPk
pgbhBfl4KHMkkWhr4lPQ1/IK00UK57hv42pxYwE0h8Jln+VkIGIyQe29HsycbSRD
FDpNto9sRJAI6LT+xa1bVlmP/SL2fTF+RuTEjmk8OO44mIaxCE5Rz+VkCOfo7uGr
ZWFdNq/1heJfsZjfUZuWEFS2z66FcXujh8WXFG9NNuVIEBQJoc7d8yFXHTNkyWjv
AgMBAAE=
-----END PUBLIC KEY-----
"
    );
    assert_eq!(
        tpm2_tpmt_public_to_pem(&ecc_public()).unwrap(),
        "-----BEGIN PUBLIC KEY-----
MHYwEAYHKoZIzj0CAQYFK4EEACIDYgAEY4HUpq68xG1ZaO+oBmWCDtiy6oBp5i3f
ooEw96gjYgv0Tgd54rn+GMn4t4OADnwsRz/L4Bgxw75GPcwAk6NOuBluCVZxvBDj
jgyPs65FnFCkCN/kUUL62l/Cm+5lgMUe
-----END PUBLIC KEY-----
"
    );
}

#[test]
fn signature_to_json() {
    assert_eq!(
        text(tpm2_tpmt_signature_to_json(&rsa_signature())),
        format!(r#"{{"sigAlg":"RSAPSS","signature":{{"hash":"SHA256","sig":"{RSA_SIG}"}}}}"#)
    );
    assert_eq!(
        text(tpm2_tpmt_signature_to_json(&ecc_signature())),
        format!(
            r#"{{"sigAlg":"ECDSA","signature":{{"hash":"SHA384","signatureR":"{ECC_R}","signatureS":"{ECC_S}"}}}}"#
        )
    );
    assert_eq!(
        text(tpm2_tpmt_signature_to_json(&TpmtSignature::Null)),
        r#"{"sigAlg":"NULL"}"#
    );
}

#[test]
fn attest_info_to_json() {
    let quote = TpmsAttest {
        magic: TPM2_GENERATED_VALUE,
        qualified_signer: unhex(
            "000b8f80817492905f8b4014186c828a5e0191d5146c70e644af0605e2cdd2093bfd",
        ),
        extra_data: Vec::new(),
        clock_info: TpmsClockInfo {
            clock: 8726451,
            reset_count: 72,
            restart_count: 0,
            safe: 1,
        },
        firmware_version: 4294967300,
        attested: TpmuAttest::Quote {
            pcr_select: tpm2_tpml_pcr_selection_from_mask(64191, TPM2_ALG_SHA256),
            pcr_digest: unhex("4cdecd069d7522065dfa70e6d31292fe87ee99d0053d5582abddb2a6b5c2640c"),
        },
    };
    assert_eq!(
        text(tpm2_attest_info_to_json(
            &TpmtScheme::new(TPM2_ALG_RSAPSS, TPM2_ALG_SHA256),
            &quote
        )),
        r#"{"sig_scheme":{"scheme":"RSAPSS","details":{"hashAlg":"SHA256"}},"attest":{"magic":"VALUE","type":"ATTEST_QUOTE","qualifiedSigner":"000b8f80817492905f8b4014186c828a5e0191d5146c70e644af0605e2cdd2093bfd","extraData":"","clockInfo":{"clock":8726451,"resetCount":72,"restartCount":0,"safe":"YES"},"firmwareVersion":4294967300,"attested":{"pcrSelect":[{"hash":"SHA256","pcrSelect":[0,1,2,3,4,5,7,9,11,12,13,14,15]}],"pcrDigest":"4cdecd069d7522065dfa70e6d31292fe87ee99d0053d5582abddb2a6b5c2640c"}}}"#
    );

    let nv = TpmsAttest {
        magic: TPM2_GENERATED_VALUE,
        qualified_signer: unhex(
            "000cf8d4b1e869e68f96f37b3cbe1106fd5566fa2de9ffbe3ab5a7b9a3193e10e35e7072bd7c3d3c4d081c931511e7aa5166",
        ),
        extra_data: unhex("000b7c88777e5165ac16f59fb7f74c6d54a2f77a2266974d6f811f2d4ee575203667"),
        clock_info: TpmsClockInfo {
            clock: 25924398,
            reset_count: 151,
            restart_count: 1,
            safe: 1,
        },
        firmware_version: 8589934602,
        attested: TpmuAttest::Nv {
            index_name: unhex(
                "000b743f1f9cf4b7e7f0e4e5d234d72310b4661c2b30d51801c8096e104325ccce9d",
            ),
            offset: 0,
            nv_contents: unhex("aefb5cd55ce0546baacb0ed96440eb796a0f10091f5c22b3c3b1d207ed338c7e"),
        },
    };
    assert_eq!(
        text(tpm2_attest_info_to_json(
            &TpmtScheme::new(TPM2_ALG_ECDSA, TPM2_ALG_SHA384),
            &nv
        )),
        r#"{"sig_scheme":{"scheme":"ECDSA","details":{"hashAlg":"SHA384"}},"attest":{"magic":"VALUE","type":"ATTEST_NV","qualifiedSigner":"000cf8d4b1e869e68f96f37b3cbe1106fd5566fa2de9ffbe3ab5a7b9a3193e10e35e7072bd7c3d3c4d081c931511e7aa5166","extraData":"000b7c88777e5165ac16f59fb7f74c6d54a2f77a2266974d6f811f2d4ee575203667","clockInfo":{"clock":25924398,"resetCount":151,"restartCount":1,"safe":"YES"},"firmwareVersion":8589934602,"attested":{"indexName":"000b743f1f9cf4b7e7f0e4e5d234d72310b4661c2b30d51801c8096e104325ccce9d","offset":0,"nvContents":"aefb5cd55ce0546baacb0ed96440eb796a0f10091f5c22b3c3b1d207ed338c7e"}}}"#
    );
}

#[test]
fn public_to_json() {
    assert_eq!(
        text(tpm2_tpmt_public_to_json(&rsa_public())),
        format!(
            r#"{{"type":"RSA","nameAlg":"SHA256","objectAttributes":327922,"authPolicy":"","parameters":{{"symmetric":{{"algorithm":"NULL"}},"scheme":{{"scheme":"RSAPSS","details":{{"hashAlg":"SHA256"}}}},"keyBits":2048,"exponent":0}},"unique":"{RSA_N}"}}"#
        )
    );
    assert_eq!(
        text(tpm2_tpmt_public_to_json(&ecc_public())),
        format!(
            r#"{{"type":"ECC","nameAlg":"SHA384","objectAttributes":327922,"authPolicy":"","parameters":{{"symmetric":{{"algorithm":"NULL"}},"scheme":{{"scheme":"ECDSA","details":{{"hashAlg":"SHA384"}}}},"curveID":"NIST_P384","kdf":{{"scheme":"NULL"}}}},"unique":{{"x":"{ECC_X}","y":"{ECC_Y}"}}}}"#
        )
    );
}

#[test]
fn nv_public_to_json() {
    let nv_public = TpmsNvPublic {
        nv_index: 0x01d10202,
        name_alg: TPM2_ALG_SHA256,
        attributes: TPMA_NV_CLEAR_STCLEAR
            | TPMA_NV_ORDERLY
            | TPMA_NV_POLICYWRITE
            | TPMA_NV_OWNERREAD
            | TPMA_NV_AUTHREAD
            | TPMA_NV_WRITTEN
            | (TPM2_NT_EXTEND << 4),
        auth_policy: unhex("c0f52d0be7f6c1666d90a181a99a74b99c5e0bfd00bc52cc27ae0e66d89afcf5"),
        data_size: 32,
    };
    assert_eq!(
        text(tpm2_tpms_nv_public_to_json(&nv_public)),
        r#"{"nvIndex":30474754,"nameAlg":"SHA256","attributes":738590792,"authPolicy":"c0f52d0be7f6c1666d90a181a99a74b99c5e0bfd00bc52cc27ae0e66d89afcf5","dataSize":32}"#
    );
}

fn random(size: usize) -> Vec<u8> {
    let mut data = vec![0; size];
    random_bytes(&mut data);
    data
}

fn context() -> Tpm2Context {
    let device = std::env::var("SYSTEMD_TPM2_DEVICE_TEST").expect("no TPM to test with");
    tpm2_context_new(Some(&device)).unwrap()
}

fn attestation_key(c: &Tpm2Context) -> (TpmtPublic, Tpm2Handle) {
    let template = tpm2_get_best_attestation_key_template(c).unwrap();
    let (_, key) = tpm2_create_primary(c, None, TPM2_RH_OWNER, &template, None).unwrap();
    (template, key)
}

fn check_signature(public: &TpmtPublic, signature: &TpmtSignature) {
    match (&public.parameters, signature) {
        (
            TpmuPublicParms::Rsa {
                scheme, key_bits, ..
            },
            TpmtSignature::Rsa { sig_alg, hash, sig },
        ) => {
            assert_eq!((scheme.scheme, scheme.hash_alg), (*sig_alg, *hash));
            assert_eq!(sig.len(), usize::from(key_bits / 8));
        }
        (
            TpmuPublicParms::Ecc {
                scheme, curve_id, ..
            },
            TpmtSignature::Ecc {
                sig_alg,
                hash,
                signature_r,
                signature_s,
            },
        ) => {
            assert_eq!((scheme.scheme, scheme.hash_alg), (*sig_alg, *hash));
            let size = if *curve_id == TPM2_ECC_NIST_P256 {
                32
            } else {
                48
            };
            assert_eq!((signature_r.len(), signature_s.len()), (size, size));
        }
        _ => panic!("The signature is not one of the key: {signature:?}"),
    }
}

#[test]
#[ignore = "needs a TPM"]
fn quote() {
    let c = context();
    let (template, key) = attestation_key(&c);
    let pcrs = tpm2_tpml_pcr_selection_from_mask(191, TPM2_ALG_SHA256);
    let (quote, signature) = tpm2_quote(&c, None, None, Some(&key), Some(b"foo"), &pcrs).unwrap();
    assert_eq!(
        (quote.magic, quote.extra_data.as_slice()),
        (TPM2_GENERATED_VALUE, &b"foo"[..])
    );
    let TpmuAttest::Quote { pcr_select, .. } = quote.attested else {
        panic!()
    };
    assert_eq!(pcr_select, pcrs);
    check_signature(&template, &signature);
}

#[test]
#[ignore = "needs a TPM"]
fn nv_certify() {
    let c = context();
    let data = random(16);
    let (nv_index, nv_handle) = tpm2_define_data_nv_index(&c, None, 0, &data).unwrap();
    let nv_public = TpmsNvPublic {
        nv_index,
        name_alg: TPM2_ALG_SHA256,
        attributes: TPM2_NT_ORDINARY | TPMA_NV_AUTHWRITE | TPMA_NV_AUTHREAD | TPMA_NV_NO_DA,
        auth_policy: Vec::new(),
        data_size: 16,
    };
    let nv_name = tpm2_get_name(&c, &nv_handle).unwrap();
    let (template, key) = attestation_key(&c);
    let (info, signature) = tpm2_nv_certify(
        &c,
        None,
        None,
        None,
        Some(&key),
        &nv_public,
        &nv_handle,
        Some(b"bar"),
    )
    .unwrap();
    tpm2_undefine_nv_index(&c, None, nv_index, &nv_handle).unwrap();

    assert_eq!(
        (info.magic, info.extra_data.as_slice()),
        (TPM2_GENERATED_VALUE, &b"bar"[..])
    );
    let TpmuAttest::Nv {
        index_name,
        offset,
        nv_contents,
    } = info.attested
    else {
        panic!()
    };
    assert_eq!(
        (hexmem(index_name), offset, nv_contents),
        (hexmem(nv_name), 0, data)
    );
    check_signature(&template, &signature);
}

#[test]
#[ignore = "needs a TPM"]
fn get_session_audit_digest() {
    let c = context();
    let (template, key) = attestation_key(&c);
    let session = tpm2_make_exclusive_audit_session(&c).unwrap();
    let pcrs = tpm2_tpml_pcr_selection_from_mask(191, TPM2_ALG_SHA256);
    tpm2_quote(&c, None, Some(&session), Some(&key), None, &pcrs).unwrap();
    let (info, signature) =
        tpm2_get_session_audit_digest(&c, None, None, &session, Some(&key), Some(b"foo")).unwrap();
    assert_eq!(
        (info.magic, info.extra_data.as_slice()),
        (TPM2_GENERATED_VALUE, &b"foo"[..])
    );
    let TpmuAttest::SessionAudit {
        exclusive_session,
        session_digest,
    } = info.attested
    else {
        panic!()
    };
    assert_eq!((exclusive_session, session_digest.len()), (1, 32));
    check_signature(&template, &signature);
}

#[test]
#[ignore = "needs a TPM"]
fn nv_index_read() {
    let c = context();
    let max = usize::from(c.max_nv_buffer_size());
    // Of more than one command, of exactly one, and of less than one. The largest index of swtpm has 2048 bytes.
    for size in [max + max / 2 + 7, max, 36] {
        let data = random(size);
        let (nv_index, nv_handle) = tpm2_define_data_nv_index(&c, None, 0, &data).unwrap();
        assert_eq!(
            tpm2_read_nv_index(&c, None, nv_index, &nv_handle).unwrap(),
            data
        );
        assert_eq!(
            tpm2_define_data_nv_index(&c, None, nv_index, &data).err(),
            Some(Errno::EEXIST)
        );
        tpm2_undefine_nv_index(&c, None, nv_index, &nv_handle).unwrap();
        assert!(!tpm2_get_capability_handle(&c, nv_index).unwrap());
    }
    assert_eq!(
        tpm2_define_data_nv_index(&c, None, 0, &[]).err(),
        Some(Errno::EINVAL)
    );
}

#[test]
#[ignore = "needs a TPM"]
fn seal_data() {
    let c = context();
    let (_, primary) = {
        let template = tpm2_get_best_srk_template(&c).unwrap();
        tpm2_create_primary(&c, None, TPM2_RH_OWNER, &template, None).unwrap()
    };
    let session = tpm2_make_encryption_session(&c, Some(&primary), None).unwrap();
    // A policy that anybody can satisfy once: the one of an empty session is all zeroes, which is no policy.
    let mut policy = vec![0; 32];
    tpm2_calculate_policy_auth_value(&mut policy).unwrap();
    let (public, private) =
        tpm2_seal_data(&c, b"secret", &primary, Some(&session), Some(&policy)).unwrap();

    let policy_session = tpm2_make_policy_session(&c, None, None).unwrap();
    assert_eq!(tpm2_policy_auth_value(&c, &policy_session).unwrap(), policy);
    let unsealed = tpm2_unseal_data(
        &c,
        &public,
        &private,
        &primary,
        Some(&policy_session),
        Some(&session),
    )
    .unwrap();
    assert_eq!(&unsealed[..], b"secret");

    let wrong = tpm2_make_policy_session(&c, None, None).unwrap();
    assert!(tpm2_unseal_data(&c, &public, &private, &primary, Some(&wrong), None).is_err());
}
