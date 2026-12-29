//! What systemd-journal-remote, systemd-journal-upload and systemd-journal-gatewayd have in common: a small
//! HTTP server and client, which stand in for libmicrohttpd and libcurl, and the helpers around them.

pub mod event_util;
mod hpack;
mod http2;
pub mod http_client;
pub mod http_proxy;
pub mod http_request;
pub mod http_server;
mod http_socks;
pub mod http_transport;
pub mod journal_compression_util;
pub mod journal_header_util;
pub mod microhttpd_util;
pub mod tls;
mod tls_libcrypto;
pub mod x509;
