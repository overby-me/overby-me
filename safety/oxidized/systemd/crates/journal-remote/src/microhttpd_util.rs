//! `src/shared/microhttpd-util.c`: simple responses, and who may talk to us.

use sd_basic::{Errno, Result, log_debug, log_error, log_warning};
use sd_shared::log_error_synthetic;

use crate::http_server::{Action, Body, Peer, Response};
use crate::x509::{Certificate, Library};

/// `message` without its newline.
pub fn mhd_respond_with_encoding(status: u16, encoding: Option<&str>, message: &str) -> Action {
    log_debug!("Queueing response {status}: {message}");
    let mut headers = Vec::new();
    if let Some(encoding) = encoding {
        headers.push(("Accept-Encoding", encoding.to_owned()));
    }
    headers.push(("Content-Type", "text/plain".to_owned()));
    Action::Respond(Response {
        status,
        headers,
        body: Body::Bytes(format!("{message}\n").into_bytes()),
    })
}

pub fn mhd_respond(status: u16, message: &str) -> Action {
    mhd_respond_with_encoding(status, None, message)
}

/// `setup_gnutls_logger()`. rustls has nothing to log for these, but the names are checked all the same.
pub fn setup_gnutls_logger(categories: &[String]) -> Result {
    const CATEGORIES: &[&str] = &[
        "0", "1", "audit", "2", "assert", "3", "hsk", "ext", "4", "rec", "5", "dtls", "6", "buf",
        "7", "write", "read", "8", "9", "enc", "int", "all",
    ];
    if let Some(cat) = categories
        .iter()
        .find(|c| !CATEGORIES.contains(&c.as_str()))
    {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "No such log category: {cat}"
        ));
    }
    if !categories.is_empty() {
        log_debug!("GnuTLS is not used, ignoring its logging categories.");
    }
    Ok(())
}

/// Whether the client has a certificate that we trust. Returns its distinguished name, or what to answer.
pub fn check_permissions(peer: &Peer<'_>) -> std::result::Result<String, Action> {
    let Some(tls) = peer.tls else {
        log_error!("MHD_get_connection_info failed: session is unencrypted");
        return Err(mhd_respond(403, "Encrypted connection is required"));
    };

    if peer.certificates.is_empty() {
        log_error!("Failed to retrieve certificate chain");
        return Err(mhd_respond(
            401,
            "Authorization through certificate is required",
        ));
    }
    let chain: Vec<_> = peer
        .certificates
        .iter()
        .map_while(|c| Certificate::from_der(c, Library::GnuTls))
        .collect();
    let Some(client) = chain.first() else {
        log_error!("Failed to import client certificate");
        return Err(mhd_respond(
            401,
            "Authorization through certificate is required",
        ));
    };

    let Some(name) = client.distinguished_name() else {
        log_error!("gnutls_x509_crt_get_dn failed");
        return Err(mhd_respond(
            401,
            "Failed to determine distinguished name from certificate",
        ));
    };
    log_debug!("Connection from {name}");

    if let Err(e) = tls.verify_client(&chain) {
        log_debug!(
            "Certificate status: The certificate is NOT trusted. {}",
            e.gnutls_status()
        );
        log_warning!("Client is not authorized");
        return Err(mhd_respond(
            401,
            "Client certificate not signed by recognized authority",
        ));
    }
    log_debug!("Certificate status: The certificate is trusted. ");
    Ok(name)
}
