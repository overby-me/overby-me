use sd_basic::creds_util::*;
use sd_basic::log::LOG_DEBUG;
use sd_basic::time::USEC_INFINITY;
use sd_basic::user_util::UID_INVALID;
use sd_shared::crypto_util::dlopen_libcrypto;

use super::*;

/// The types without a host key, with storage root key and with the legacy template.
#[test]
#[ignore = "needs a TPM"]
fn credentials() {
    dlopen_libcrypto(LOG_DEBUG).unwrap();
    install();
    let device = std::env::var("SYSTEMD_TPM2_DEVICE_TEST").expect("no TPM to test with");
    let tpm2 = Tpm2Parameters {
        device: Some(&device),
        hash_pcr_mask: 1 << 7 | 1 << 16,
        ..Default::default()
    };
    let none = CredentialFlags::empty();
    let encrypt = |key, name| {
        encrypt_credential_full(
            key,
            Some(name),
            USEC_INFINITY,
            USEC_INFINITY,
            &tpm2,
            UID_INVALID,
            b"data",
            none,
        )
    };
    let decrypt = |name, data: &[u8]| {
        decrypt_credential_full(Some(name), USEC_INFINITY, &tpm2, UID_INVALID, data, none)
    };

    for key in [
        CRED_AES256_GCM_BY_TPM2_HMAC,
        CRED_AES256_GCM_BY_TPM2_HMAC_PINNED_SRK,
    ] {
        let c = encrypt(key, "x").unwrap();
        assert_eq!(c[..16], key.bytes);
        assert_eq!(decrypt("x", &c).unwrap(), b"data");
        assert_eq!(decrypt("y", &c), Err(Errno::EDESTADDRREQ));

        // The mask of PCRs is part of the policy.
        let mut other = c.clone();
        other[48] ^= 1;
        assert_eq!(decrypt("x", &other), Err(Errno::EPERM));
        // The rest is authenticated.
        let mut damaged = c.clone();
        *damaged.last_mut().unwrap() ^= 1;
        assert_eq!(decrypt("x", &damaged), Err(Errno::EBADMSG));
        for size in 0..c.len() {
            assert!(decrypt("x", &c[..size]).is_err(), "{size}");
        }
    }

    let missing = Tpm2Parameters {
        pubkey_path: Some("/nonexistent"),
        ..tpm2
    };
    let key = CRED_AES256_GCM_BY_TPM2_HMAC_WITH_PK;
    let r = encrypt_credential_full(
        key,
        None,
        USEC_INFINITY,
        USEC_INFINITY,
        &missing,
        UID_INVALID,
        b"",
        none,
    );
    assert_eq!(r, Err(Errno::ENOENT));
}
