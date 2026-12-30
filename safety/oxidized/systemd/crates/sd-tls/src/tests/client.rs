use rustls::pki_types::pem::PemObject;
use rustls::{AlertDescription, CertificateError};

use super::*;
use crate::tls::{VerifyServer, certificate_error};

const SERVER: &[u8] = include_bytes!("pki/server.crt");

/// The server learns that it is about its certificate. From the runner of BoringSSL: CertificateVerificationFail-Client-*
#[test]
fn what_a_refused_server_is_told() {
    let server = CertificateDer::from_pem_slice(SERVER).unwrap();
    let ours = Verify {
        trust: Arc::new(TrustStore::empty()),
        peer: Some(Peer::Host("localhost".into())),
    };
    let curl = VerifyServer {
        trust: Some(crate::x509::TrustStore::empty()),
        host: "localhost".into(),
    };
    let refusals = [
        ours.verify_at(now_seconds(), &server, &[]),
        curl.verify_at(now_seconds(), &server, &[]),
    ];
    let texts = [
        "certificate verify failed: unable to get local issuer certificate",
        "SSL certificate OpenSSL verify result: unable to get local issuer certificate (20)",
    ];
    for (refusal, text) in refusals.into_iter().zip(texts) {
        let e = refusal.unwrap_err();
        assert_eq!(certificate_error(&e).as_deref(), Some(text));
        let Error::InvalidCertificate(e @ CertificateError::Other(_)) = e else {
            panic!("{e:?}");
        };
        assert_eq!(
            AlertDescription::from(e),
            AlertDescription::CertificateUnknown
        );
    }
    assert_eq!(certificate_error(&Error::DecryptError), None);
}
