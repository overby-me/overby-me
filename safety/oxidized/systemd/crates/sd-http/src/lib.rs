//! What systemd uses of libcurl. The rules and the messages are those of curl 8.23, from whose sources (MIT-like, see `LICENSE`) some
//! functions are translated.
//!
//! There is: HTTP/1.1, and HTTP/2 over TLS if the server wants it, HTTP and SOCKS proxies from the environment, redirects, `file://`,
//! international names of hosts, and transfers in an event loop with progress and timeouts. [`http_client`] waits for the answer,
//! [`curl_util`] does not. There is not: other protocols, HTTP/3, compressed answers, cookies, `.netrc`, and any authentication but what
//! is in the URL or a header.

pub mod codes;
pub mod curl_util;
mod date;
mod hpack;
mod http2;
pub mod http_client;
pub mod http_proxy;
mod http_socks;
pub mod http_transport;
mod transfer;
mod url_host;
mod wait;

pub use sd_tls::{tls, x509};

#[cfg(test)]
#[path = "tests/curl_vectors.rs"]
mod curl_vectors;
