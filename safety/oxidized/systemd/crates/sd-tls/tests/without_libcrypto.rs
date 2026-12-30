//! Without libcrypto nobody can say whom to trust. Then there is no TLS, instead of one that trusts anybody. The crates of `CRYPTO=rust` do not
//! need it. This is a program of its own, as a library stays loaded.

use sd_basic::dlfcn_util::block_dlopen;
use sd_tls::tls::{ServerTls, client_config};
use sd_tls::x509::TrustStore;

const CA: &[u8] = include_bytes!("../src/tests/pki/ca.crt");
const KEY: &[u8] = include_bytes!("../src/tests/pki/self-p521.sec1");

#[test]
fn there_is_no_tls_without_libcrypto() {
    block_dlopen();
    let client = |trust| client_config("localhost", None, trust, false).map_err(|e| e.to_string());
    let server = ServerTls::new(KEY, CA, Some(CA)).err();
    if cfg!(crypto_in_rust) {
        assert!(TrustStore::from_pem(CA).is_some());
        assert!(client(None).is_ok());
        assert!(client(Some(TrustStore::empty())).is_ok());
        return;
    }
    let message = "Certificates cannot be checked, since neither libcrypto.so.4 nor libcrypto.so.3 can be loaded";
    assert_eq!(client(None).err().as_deref(), Some(message));
    assert_eq!(
        client(Some(TrustStore::empty())).err().as_deref(),
        Some(message)
    );
    assert_eq!(server.as_deref(), Some(message));
    assert!(TrustStore::from_pem(CA).is_none());
}
