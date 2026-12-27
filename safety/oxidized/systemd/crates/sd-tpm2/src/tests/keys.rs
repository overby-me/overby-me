//! The parts of test-tpm2.c about templates, primary keys and what a TPM can do. What needs a TPM runs with
//! `--ignored`, and the device string of a swtpm in $SYSTEMD_TPM2_DEVICE_TEST.

use sd_basic::hexdecoct::hexmem;

use crate::tpm2_util::*;
use crate::tss::esys::Tr;
use crate::tss::*;

fn context() -> Tpm2Context {
    let device = std::env::var("SYSTEMD_TPM2_DEVICE_TEST").expect("no TPM to test with");
    tpm2_context_new(Some(&device)).unwrap()
}

/// The fields that the checks look at: symmetric key size, bits or curve.
fn check_parameters(t: &TpmtPublic, sym_bits: u16, bits_or_curve: u16) {
    let sym = TpmtSymDef {
        algorithm: TPM2_ALG_AES,
        key_bits: sym_bits,
        mode: TPM2_ALG_CFB,
    };
    match t.parameters {
        TpmuPublicParms::Rsa {
            symmetric,
            scheme,
            key_bits,
            ..
        } => {
            assert_eq!(
                (symmetric, scheme.scheme, key_bits),
                (sym, TPM2_ALG_NULL, bits_or_curve)
            );
        }
        TpmuPublicParms::Ecc {
            symmetric,
            scheme,
            curve_id,
            kdf,
        } => {
            assert_eq!(
                (symmetric, scheme.scheme, kdf.scheme),
                (sym, TPM2_ALG_NULL, TPM2_ALG_NULL)
            );
            assert_eq!(curve_id, bits_or_curve);
        }
        _ => panic!("not an asymmetric key"),
    }
}

fn check_srk_template(t: &TpmtPublic) {
    assert_eq!(
        (t.name_alg, t.object_attributes),
        (TPM2_ALG_SHA256, 0x30472)
    );
    check_parameters(
        t,
        128,
        if t.type_() == TPM2_ALG_RSA {
            2048
        } else {
            TPM2_ECC_NIST_P256
        },
    );
}

#[test]
fn get_srk_template() {
    for alg in [TPM2_ALG_RSA, TPM2_ALG_ECC] {
        let t = tpm2_get_srk_template(alg).unwrap();
        assert_eq!(t.type_(), alg);
        check_srk_template(&t);
    }
}

fn check_ek_template(profile: Tpm2EKTemplateProfile, t: &TpmtPublic) {
    use Tpm2EKTemplateProfile::*;
    let high = TPMA_OBJECT_FIXEDTPM
        | TPMA_OBJECT_FIXEDPARENT
        | TPMA_OBJECT_SENSITIVEDATAORIGIN
        | TPMA_OBJECT_ADMINWITHPOLICY
        | TPMA_OBJECT_RESTRICTED
        | TPMA_OBJECT_DECRYPT
        | TPMA_OBJECT_USERWITHAUTH;
    let (alg, hash, bits_or_curve) = match profile {
        Rsa2048Legacy | Rsa2048 => (TPM2_ALG_RSA, TPM2_ALG_SHA256, 2048),
        EccNistP256Legacy | EccNistP256 => (TPM2_ALG_ECC, TPM2_ALG_SHA256, TPM2_ECC_NIST_P256),
        EccNistP384 => (TPM2_ALG_ECC, TPM2_ALG_SHA384, TPM2_ECC_NIST_P384),
        Rsa3072 => (TPM2_ALG_RSA, TPM2_ALG_SHA384, 3072),
    };
    let legacy = matches!(profile, Rsa2048Legacy | EccNistP256Legacy);
    let (attributes, policy) = match (legacy, hash) {
        (true, _) => (
            high & !TPMA_OBJECT_USERWITHAUTH,
            "837197674484B3F81A90CC8D46A5D724FD52D76E06520B64F2A1DA1B331469AA",
        ),
        (_, TPM2_ALG_SHA256) => (
            high,
            "CA3D0A99A2B93906F7A3342414EFCFB3A385D44CD1FD459089D19B5071C0B7A0",
        ),
        _ => (
            high,
            "B26E7D28D11A50BC53D882BCF5FD3A1A074148BB35D3B4E4CB1C0AD9BDE419CACB47BA09699646150F9FC000F3F80E12",
        ),
    };
    assert_eq!(
        (t.type_(), t.name_alg, t.object_attributes),
        (alg, hash, attributes)
    );
    assert_eq!(hexmem(&t.auth_policy).to_uppercase(), policy);
    check_parameters(
        t,
        if hash == TPM2_ALG_SHA256 { 128 } else { 256 },
        bits_or_curve,
    );
}

const PROFILES: [Tpm2EKTemplateProfile; 6] = [
    Tpm2EKTemplateProfile::Rsa2048Legacy,
    Tpm2EKTemplateProfile::EccNistP256Legacy,
    Tpm2EKTemplateProfile::Rsa2048,
    Tpm2EKTemplateProfile::EccNistP256,
    Tpm2EKTemplateProfile::EccNistP384,
    Tpm2EKTemplateProfile::Rsa3072,
];

#[test]
fn get_default_ek_template() {
    for profile in PROFILES {
        check_ek_template(profile, &tpm2_get_default_ek_template(profile));
    }
}

#[test]
fn vendor_info_to_modalias() {
    let info = Tpm2VendorInfo {
        level: 0,
        revision_major: 1,
        revision_minor: 64,
        day_of_year: 75,
        year: 2019,
        vendor_tpm_type: 0x1a,
        firmware_version_major: 7,
        firmware_version_minor: 85,
        firmware_version2: 4555,
        family_indicator: "2.0".to_owned(),
        manufacturer: "IFX".to_owned(),
        vendor_string: "SLB9670".to_owned(),
    };
    assert_eq!(
        tpm2_vendor_info_to_modalias(&info),
        "fi2.0:lv0:rv1.64:sy2019:sd75:mfIFX:vsSLB9670:ty1a:fw7.85.4555:"
    );
}

#[test]
#[ignore = "needs a TPM"]
fn capabilities() {
    let c = context();
    let sym = |key_bits| TpmuPublicParms::SymCipher {
        sym: TpmtSymDef {
            key_bits,
            ..TpmtSymDef::AES_128_CFB
        },
    };
    assert!(!tpm2_test_parms(&c, &sym(1)));
    assert!(tpm2_test_parms(&c, &sym(128)));

    assert!(!tpm2_supports_alg(&c, 0));
    assert!(!tpm2_supports_alg(&c, 0x45));
    for alg in [TPM2_ALG_RSA, TPM2_ALG_AES, TPM2_ALG_CFB] {
        assert!(tpm2_supports_alg(&c, alg));
    }
    for command in [
        0x8000_0000,
        0x4000_0000,
        0x0010_0000,
        0x8000_0144,
        0x4000_0144,
        0x0010_0144,
    ] {
        assert!(!tpm2_supports_command(&c, command));
    }
    for command in [
        TPM2_CC_Startup,
        TPM2_CC_StartAuthSession,
        TPM2_CC_Create,
        TPM2_CC_CreatePrimary,
        TPM2_CC_Unseal,
    ] {
        assert!(tpm2_supports_command(&c, command));
    }
    assert!([22, 34, 50, 66].contains(&tpm2_max_data_size(&c).unwrap()));
    check_srk_template(&tpm2_get_best_srk_template(&c).unwrap());

    let info = tpm2_get_vendor_info(&c).unwrap();
    assert_eq!(
        (info.family_indicator.as_str(), info.manufacturer.as_str()),
        ("2.0", "IBM")
    );
}

fn same_object(a: &Tpm2Object, b: &Tpm2Object) {
    assert_eq!(a.public, b.public);
    assert_eq!(a.name, b.name);
    assert_eq!(a.qname, b.qname);
}

#[test]
#[ignore = "needs a TPM"]
fn get_or_create_srk() {
    let c = context();
    let (_, srk) = tpm2_get_or_create_srk(&c, None).unwrap();
    same_object(&srk, &tpm2_get_srk(&c, None).unwrap().unwrap());
    let (new, again) = tpm2_get_or_create_srk(&c, None).unwrap();
    assert!(!new);
    same_object(&srk, &again);
    assert_eq!(
        tpm2_index_from_handle(&c, &again.handle).unwrap(),
        TPM2_SRK_HANDLE
    );
}

#[test]
#[ignore = "needs a TPM"]
fn get_ek_template() {
    let c = context();
    for profile in PROFILES {
        check_ek_template(profile, &tpm2_get_ek_template(&c, None, profile).unwrap());
    }
}

/// Upstream accepts a TPM without certificate, ours has to have one (`swtpm.nu --ek`).
#[test]
#[ignore = "needs a TPM with an EK certificate"]
fn get_or_create_ek() {
    let c = context();
    // swtpm_setup leaves the key there that the certificate is for.
    let old = tpm2_get_ek(&c, None).unwrap();
    if let Some(old) = &old {
        let password = Tr::password();
        let owner = Tr::permanent(TPM2_RH_OWNER);
        c.esys()
            .evict_control(
                &owner,
                old.handle.tr(),
                [Some(&password), None, None],
                TPM2_EK_HANDLE,
            )
            .unwrap();
    }
    let (new, ek) = tpm2_get_or_create_ek(&c, None).unwrap();
    assert!(new);
    assert!(old.is_none_or(|o| o.public.type_() != ek.public.type_() || o.public == ek.public));
    assert!(PROFILES.iter().any(|p| {
        let t = tpm2_get_default_ek_template(*p);
        t.auth_policy == ek.public.auth_policy && t.parameters == ek.public.parameters
    }));
    same_object(&ek, &tpm2_get_ek(&c, None).unwrap().unwrap());

    let session = tpm2_open_ek_user_policy_session(&c, None, &ek.handle, None).unwrap();
    assert_eq!(
        session.is_none(),
        ek.public.object_attributes & TPMA_OBJECT_USERWITHAUTH != 0
    );
}

#[test]
#[ignore = "needs a TPM"]
fn context_saving() {
    let c = context();
    let template = tpm2_get_best_attestation_key_template(&c).unwrap();
    let (public, handle) =
        tpm2_create_primary(&c, None, TPM2_RH_ENDORSEMENT, &template, None).unwrap();
    let name = tpm2_get_name(&c, &handle).unwrap();
    let context = tpm2_save_handle_context(&c, &handle).unwrap();
    drop(handle);

    let data = tpm2_marshal_saved_handle_context(&context);
    let unmarshalled = tpm2_unmarshal_saved_handle_context(&data).unwrap();
    assert_eq!(context, unmarshalled);
    let (loaded, handle) = tpm2_load_saved_handle_context(&c, &unmarshalled).unwrap();
    assert_eq!(loaded, name);
    assert_eq!(tpm2_read_public(&c, None, &handle).unwrap().0, public);
}

#[test]
#[ignore = "needs a TPM"]
fn create_and_load() {
    let c = context();
    let (_, srk) = tpm2_get_or_create_srk(&c, None).unwrap();
    let session = tpm2_make_encryption_session(&c, Some(&srk.handle), None).unwrap();
    let mut template = tpm2_get_srk_template(TPM2_ALG_ECC).unwrap();
    template.object_attributes &= !TPMA_OBJECT_NODA;
    let (public, private) = tpm2_create(&c, &srk.handle, Some(&session), &template, None).unwrap();
    assert_eq!(
        tpm2_unmarshal_public(&tpm2_marshal_public(&public)).unwrap(),
        public
    );
    assert_eq!(
        tpm2_unmarshal_private(&tpm2_marshal_private(&private)).unwrap(),
        private
    );
    let handle = tpm2_load(&c, &srk.handle, Some(&session), &public, &private).unwrap();
    assert_eq!(
        tpm2_read_public(&c, Some(&session), &handle).unwrap().0,
        public
    );

    let mut foreign = private;
    *foreign.last_mut().unwrap() ^= 1;
    let e = tpm2_load(&c, &srk.handle, Some(&session), &public, &foreign).err();
    assert_eq!(e, Some(sd_basic::Errno::EREMOTE));
}
