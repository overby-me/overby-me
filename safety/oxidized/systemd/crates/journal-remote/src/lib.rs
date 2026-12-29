//! What systemd-journal-remote, systemd-journal-upload and systemd-journal-gatewayd have in common: a small
//! HTTP server, which stands in for libmicrohttpd, and the helpers around it. The client is in `sd-http`.

pub mod event_util;
pub mod http_request;
pub mod http_server;
pub mod journal_compression_util;
pub mod journal_header_util;
pub mod microhttpd_util;

pub use sd_http::{http_client, http_proxy, http_transport};
pub use sd_tls::{tls, x509};
