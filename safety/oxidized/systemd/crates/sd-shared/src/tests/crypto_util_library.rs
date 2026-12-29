//! What only libcrypto can do, and what the tests of both ways take it for.

use sd_basic::hexdecoct::unhexmem;

use super::*;
use crate::crypto_util::{
    NID_X9_62_PRIME256V1, parse_openssl_certificate_source_argument,
    parse_openssl_key_source_argument,
};

pub fn hex(s: &str) -> Vec<u8> {
    unhexmem(s).unwrap()
}

/// Says so if there is no libcrypto.
pub fn available() -> bool {
    let r = dlopen_libcrypto(LOG_DEBUG);
    if r.is_err() {
        eprintln!("libcrypto is not available, nothing tested");
    }
    r.is_ok()
}

fn symbol(name: &str) -> *mut c_void {
    let library = ["libcrypto.so.4", "libcrypto.so.3"]
        .iter()
        .find_map(|f| Library::open(f).ok())
        .unwrap();
    library.symbol(name, LOG_DEBUG).unwrap()
}

/// Whether the signature is the one of `msg` itself, not of a digest.
pub fn verify(public_pem: &str, sig: &[u8], msg: &[u8]) -> bool {
    type Init = unsafe extern "C" fn(*mut EVP_PKEY_CTX) -> c_int;
    type Verify =
        unsafe extern "C" fn(*mut EVP_PKEY_CTX, *const u8, usize, *const u8, usize) -> c_int;
    let pkey = openssl_pubkey_from_pem(public_pem.as_bytes()).unwrap();
    let lib = pkey.0.lib;
    // SAFETY: the types are those of the header, and all objects are valid.
    unsafe {
        let init = std::mem::transmute::<*mut c_void, Init>(symbol("EVP_PKEY_verify_init"));
        let verify = std::mem::transmute::<*mut c_void, Verify>(symbol("EVP_PKEY_verify"));
        let ctx = lib
            .own(
                (lib.EVP_PKEY_CTX_new)(pkey.0.p, null_mut()),
                "EVP_PKEY_CTX_new",
            )
            .unwrap();
        assert_eq!(init(ctx.p), 1);
        verify(ctx.p, sig.as_ptr(), sig.len(), msg.as_ptr(), msg.len()) == 1
    }
}

/// The label includes the NUL here.
pub fn rsa_oaep_decrypt(
    private_pem: &[u8],
    digest_alg: &str,
    label: Option<&[u8]>,
    data: &[u8],
) -> Option<Vec<u8>> {
    type Init = unsafe extern "C" fn(*mut EVP_PKEY_CTX) -> c_int;
    type Decrypt =
        unsafe extern "C" fn(*mut EVP_PKEY_CTX, *mut u8, *mut usize, *const u8, usize) -> c_int;
    let pkey = Pkey::from_pem(private_pem).unwrap().unwrap();
    let lib = pkey.0.lib;
    let md = fetch_digest(lib, digest_alg).unwrap();
    // SAFETY: the types are those of the header, all objects are valid, and the context owns the label.
    unsafe {
        let init = std::mem::transmute::<*mut c_void, Init>(symbol("EVP_PKEY_decrypt_init"));
        let decrypt = std::mem::transmute::<*mut c_void, Decrypt>(symbol("EVP_PKEY_decrypt"));
        let ctx = lib
            .own(
                (lib.EVP_PKEY_CTX_new)(pkey.0.p, null_mut()),
                "EVP_PKEY_CTX_new",
            )
            .unwrap();
        assert_eq!(init(ctx.p), 1);
        assert_eq!(
            (lib.EVP_PKEY_CTX_set_rsa_padding)(ctx.p, RSA_PKCS1_OAEP_PADDING),
            1
        );
        assert_eq!((lib.EVP_PKEY_CTX_set_rsa_oaep_md)(ctx.p, md.p), 1);
        if let Some(label) = label {
            let p = libc::malloc(label.len());
            p.copy_from_nonoverlapping(label.as_ptr().cast(), label.len());
            assert_eq!(
                (lib.EVP_PKEY_CTX_set0_rsa_oaep_label)(ctx.p, p, label.len() as c_int),
                1
            );
        }
        let mut out = vec![0; 1024];
        let mut size = out.len();
        let r = decrypt(
            ctx.p,
            out.as_mut_ptr(),
            &raw mut size,
            data.as_ptr(),
            data.len(),
        );
        out.truncate(size);
        (r == 1).then_some(out)
    }
}

/// A private key of 2048 bits in PEM format
pub fn rsa_pkey_new() -> Vec<u8> {
    let lib = libcrypto(LOG_DEBUG).unwrap();
    let mut pkey = null_mut();
    // SAFETY: the context is valid.
    unsafe {
        let ctx = (lib.EVP_PKEY_CTX_new_id)(EVP_PKEY_RSA, null_mut());
        let ctx = lib.own(ctx, "EVP_PKEY_CTX_new_id").unwrap();
        assert_eq!((lib.EVP_PKEY_keygen_init)(ctx.p), 1);
        assert_eq!((lib.EVP_PKEY_keygen)(ctx.p, &raw mut pkey), 1);
    }
    let pkey = lib.own(pkey, "EVP_PKEY_keygen").map(Pkey::new);
    pkey.unwrap().to_pem().unwrap()
}

#[test]
fn kdf_kb_hmac_derive_test() {
    if !available() {
        return;
    }
    let key = hex("d7ac57124f28371eacaec475b74869d26b4cd64586412a607ce0a9e0c63d468c");
    let info = hex("6721a2012d9554f5a64593ed3eaa8fe15e6a21e1c8c8736ea4d234eb55b9e31a");
    let expected = hex(
        "A9DA9CEEB9578DBE7DD2862F82898B086E85FF2D10C4E8EC5BD99D0D7F003A2DE1574EB4BD789C03EF5235259BCB3A009DA303EA4DB4CA6BF507DB7C5A063279",
    );
    let salt = Some(&b"salty chocolate"[..]);
    let derived = kdf_kb_hmac_derive("COUNTER", "SHA256", Some(&key), salt, Some(&info), None, 64);
    assert_eq!(derived.unwrap()[..], expected);
}

#[test]
fn kdf_ss_derive_test() {
    if !available() {
        return;
    }
    let check = |key: &str, salt: &str, info: &str, expected: &str| {
        let (key, salt, info, expected) = (hex(key), hex(salt), hex(info), hex(expected));
        let derived = kdf_ss_derive("SHA256", &key, Some(&salt), Some(&info), expected.len());
        assert_eq!(derived.unwrap()[..], expected);
    };
    check(
        "01166ad6b05d1fad8cdb50d1902170e9",
        "feea805789dc8d0b57da5d4d61886b1a",
        "af4cb6d1d0a996e21e3788584165e2ae",
        "46CECAB4544E11EF986641BA6F843FAFFD111D3974C34E3B9592311E8579C6BD",
    );

    check(
        "d1c39e37260d79d6e766f1d1412c4b61fc0801db469b97c897b0fbcaebea5178",
        "b75e3b65d1bb845dee581c7e14cfebc6e882946e90273b77ebe289faaf7de248",
        "ed25a0043d6c1eb28296da1f9ab138dafee18f4c937bfc43601d4ee6e7634199",
        "30EB1A1E9DEA7DE4DDB8F3FDF50A01E3",
    );
    // Same inputs as above, but derive more bytes
    check(
        "d1c39e37260d79d6e766f1d1412c4b61fc0801db469b97c897b0fbcaebea5178",
        "b75e3b65d1bb845dee581c7e14cfebc6e882946e90273b77ebe289faaf7de248",
        "ed25a0043d6c1eb28296da1f9ab138dafee18f4c937bfc43601d4ee6e7634199",
        "30EB1A1E9DEA7DE4DDB8F3FDF50A01E30581D606C1228D98AFF691DF743AC2EE9D99EFD2AE1946C079AA18C9524877FA65D5065F0DAED058AB3416AF80EB2B73",
    );
}

#[test]
fn certificate_from_provider() {
    if !available() {
        return;
    }
    let path = std::env::temp_dir().join(format!(
        "test-crypto-util-provider-{}.pem",
        std::process::id()
    ));
    std::fs::write(&path, interface_tests::CERTIFICATE).unwrap();
    let uri = format!("file:{}", path.display());
    let source = parse_openssl_certificate_source_argument("provider:default").unwrap();
    let provided = openssl_load_x509_certificate(&source, &uri).unwrap();
    assert_eq!(
        x509_fingerprint(&provided).unwrap()[..],
        hex("350e9d1f0954f010f257cff3a673909c13b254a1a20f4ca045cfd5a24ffcb485")
    );
    let missing = openssl_load_x509_certificate(&source, &format!("{uri}.missing"));
    assert_eq!(missing.err(), Some(Errno::ENOENT));
    std::fs::remove_file(path).unwrap();
}

/// An encrypted key that a provider reads: the password comes from a credential through ask-password.
#[test]
fn provider_asks_for_pin() {
    const DIRECTORY: &str = "TEST_CRYPTO_UTIL_DIRECTORY";
    if !available() {
        return;
    }
    let Some(dir) = std::env::var_os(DIRECTORY).map(std::path::PathBuf::from) else {
        // The environment is that of all tests, so that it takes a process of its own to change it.
        let dir = std::env::temp_dir().join(format!("test-crypto-util-pin-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "crypto_util::library::tests::provider_asks_for_pin",
                "--exact",
            ])
            .env(DIRECTORY, &dir)
            .env("CREDENTIALS_DIRECTORY", &dir)
            .status()
            .unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert!(status.success());
        return;
    };

    let lib = libcrypto(LOG_DEBUG).unwrap();
    let key = ecc_pkey_new(NID_X9_62_PRIME256V1).unwrap();
    // SAFETY: the cipher and the key are valid, and the password has this length.
    let pem = unsafe {
        let cipher = (lib.EVP_CIPHER_fetch)(null_mut(), c"AES-256-CBC".as_ptr(), null());
        let cipher = lib.own(cipher, "EVP_CIPHER_fetch").unwrap();
        let (p, password) = (key.0.p, b"geheim");
        write_pem(lib, "PEM_write_bio_PrivateKey", |bio| {
            (lib.PEM_write_bio_PrivateKey)(
                bio,
                p,
                cipher.p.cast(),
                password.as_ptr(),
                6,
                null(),
                null_mut(),
            )
        })
    };
    std::fs::write(dir.join("key.pem"), pem.unwrap()).unwrap();
    std::fs::write(dir.join("right"), "geheim").unwrap();
    std::fs::write(dir.join("wrong"), "falsch").unwrap();

    let uri = format!("file:{}/key.pem", dir.display());
    let source = parse_openssl_key_source_argument("provider:default").unwrap();
    let load = |credential| {
        let request = AskPasswordRequest {
            credential: Some(credential),
            ..Default::default()
        };
        openssl_load_private_key_with_request(&source, &uri, &request)
    };
    let ui = lib.ui.as_ref().unwrap();
    // SAFETY: the function takes no arguments.
    let default_method = || unsafe { (ui.UI_get_default_method)() };
    let before = default_method();
    assert!(load("wrong").is_err());
    assert_eq!(default_method(), before);
    let loaded = load("right").unwrap();
    assert_ne!(default_method(), before);
    assert!(evp_pkey_eq(&loaded, &key));
    drop(loaded);
    assert_eq!(default_method(), before);
}

#[test]
fn engine() {
    if !available() {
        return;
    }
    let source = parse_openssl_key_source_argument("engine:there-is-no-such-engine").unwrap();
    assert!(openssl_load_private_key(&source, "key").is_err());
}
