//! How the programs that sign something load what `--certificate=` and `--private-key=` name. Upstream has this in each
//! of them.

use sd_basic::ask_password_api::AskPasswordRequest;
use sd_basic::time::USEC_INFINITY;
use sd_basic::{Result, log_error_errno};

use crate::crypto_util::{
    CertificateSource, CertificateSourceType, KeySource, KeySourceType, Pkey, X509,
    openssl_load_private_key_with_request, openssl_load_x509_certificate,
};
use crate::parse_argument::parse_path_argument;

/// The arguments of the options `--certificate=`, `--certificate-source=`, `--private-key=` and `--private-key-source=`
#[derive(Clone, Debug, Default)]
pub struct KeyArguments {
    pub certificate: Option<String>,
    pub certificate_source: CertificateSource,
    pub private_key: Option<String>,
    pub private_key_source: KeySource,
}

impl KeyArguments {
    pub fn load_certificate(&self, certificate: &str) -> Result<X509> {
        let path = if self.certificate_source.kind == CertificateSourceType::File {
            parse_path_argument(certificate, false)?.unwrap_or_default()
        } else {
            certificate.to_owned()
        };
        openssl_load_x509_certificate(&self.certificate_source, &path)
            .map_err(|e| log_error_errno!(e, "Failed to load X.509 certificate from {path}"))
    }

    /// `program` is what the request for the PIN of a token is called after.
    pub fn load_private_key(&self, private_key: &str, program: &str) -> Result<Pkey> {
        let path = if self.private_key_source.kind == KeySourceType::File {
            parse_path_argument(private_key, false)?.unwrap_or_default()
        } else {
            private_key.to_owned()
        };
        let request = AskPasswordRequest {
            id: Some(&format!("{program}-private-key-pin")),
            keyring: Some(&path),
            credential: Some(&format!("{program}.private-key-pin")),
            until: USEC_INFINITY,
            ..Default::default()
        };
        openssl_load_private_key_with_request(&self.private_key_source, &path, &request)
            .map_err(|e| log_error_errno!(e, "Failed to load private key from {path}"))
    }
}
