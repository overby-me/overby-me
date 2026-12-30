//! The results of a transfer, `CURLcode`, and what curl calls them.

pub type CURLcode = i32;

pub const CURLE_OK: CURLcode = 0;
pub const CURLE_UNSUPPORTED_PROTOCOL: CURLcode = 1;
pub const CURLE_URL_MALFORMAT: CURLcode = 3;
pub const CURLE_COULDNT_RESOLVE_PROXY: CURLcode = 5;
pub const CURLE_COULDNT_RESOLVE_HOST: CURLcode = 6;
pub const CURLE_COULDNT_CONNECT: CURLcode = 7;
pub const CURLE_WEIRD_SERVER_REPLY: CURLcode = 8;
pub const CURLE_HTTP2: CURLcode = 16;
pub const CURLE_PARTIAL_FILE: CURLcode = 18;
pub const CURLE_WRITE_ERROR: CURLcode = 23;
pub const CURLE_READ_ERROR: CURLcode = 26;
pub const CURLE_OUT_OF_MEMORY: CURLcode = 27;
pub const CURLE_OPERATION_TIMEDOUT: CURLcode = 28;
pub const CURLE_SSL_CONNECT_ERROR: CURLcode = 35;
pub const CURLE_FILE_COULDNT_READ_FILE: CURLcode = 37;
pub const CURLE_ABORTED_BY_CALLBACK: CURLcode = 42;
pub const CURLE_BAD_FUNCTION_ARGUMENT: CURLcode = 43;
pub const CURLE_INTERFACE_FAILED: CURLcode = 45;
pub const CURLE_TOO_MANY_REDIRECTS: CURLcode = 47;
pub const CURLE_GOT_NOTHING: CURLcode = 52;
pub const CURLE_SEND_ERROR: CURLcode = 55;
pub const CURLE_RECV_ERROR: CURLcode = 56;
pub const CURLE_SSL_CERTPROBLEM: CURLcode = 58;
pub const CURLE_PEER_FAILED_VERIFICATION: CURLcode = 60;
pub const CURLE_BAD_CONTENT_ENCODING: CURLcode = 61;
pub const CURLE_SEND_FAIL_REWIND: CURLcode = 65;
pub const CURLE_SSL_CACERT_BADFILE: CURLcode = 77;
pub const CURLE_HTTP2_STREAM: CURLcode = 92;
pub const CURLE_PROXY: CURLcode = 97;
pub const CURLE_TOO_LARGE: CURLcode = 100;

pub fn curl_easy_strerror(code: CURLcode) -> &'static str {
    match code {
        CURLE_OK => "No error",
        CURLE_UNSUPPORTED_PROTOCOL => "Unsupported protocol",
        CURLE_URL_MALFORMAT => "URL using bad/illegal format or missing URL",
        CURLE_COULDNT_RESOLVE_PROXY => "Could not resolve proxy name",
        CURLE_COULDNT_RESOLVE_HOST => "Could not resolve hostname",
        CURLE_COULDNT_CONNECT => "Could not connect to server",
        CURLE_WEIRD_SERVER_REPLY => "Weird server reply",
        CURLE_HTTP2 => "Error in the HTTP2 framing layer",
        CURLE_PARTIAL_FILE => "Transferred a partial file",
        CURLE_WRITE_ERROR => "Failed writing received data to disk/application",
        CURLE_READ_ERROR => "Failed to open/read local data from file/application",
        CURLE_OUT_OF_MEMORY => "Out of memory",
        CURLE_OPERATION_TIMEDOUT => "Timeout was reached",
        CURLE_SSL_CONNECT_ERROR => "SSL connect error",
        CURLE_FILE_COULDNT_READ_FILE => "Could not read a file:// file",
        CURLE_ABORTED_BY_CALLBACK => "Operation was aborted by an application callback",
        CURLE_BAD_FUNCTION_ARGUMENT => "A libcurl function was given a bad argument",
        CURLE_INTERFACE_FAILED => "Failed binding local connection end",
        CURLE_TOO_MANY_REDIRECTS => "Number of redirects hit maximum amount",
        CURLE_GOT_NOTHING => "Server returned nothing (no headers, no data)",
        CURLE_SEND_ERROR => "Failed sending data to the peer",
        CURLE_RECV_ERROR => "Failure when receiving data from the peer",
        CURLE_SSL_CERTPROBLEM => "Problem with the local SSL certificate",
        CURLE_PEER_FAILED_VERIFICATION => "SSL peer certificate or SSH remote key was not OK",
        CURLE_BAD_CONTENT_ENCODING => "Unrecognized or bad HTTP Content or Transfer-Encoding",
        CURLE_SEND_FAIL_REWIND => "Send failed since rewinding of the data stream failed",
        CURLE_SSL_CACERT_BADFILE => "Problem with the SSL CA cert (path? access rights?)",
        CURLE_HTTP2_STREAM => "Stream error in the HTTP/2 framing layer",
        CURLE_PROXY => "proxy handshake error",
        CURLE_TOO_LARGE => "A value or data field grew larger than allowed",
        _ => "Unknown error",
    }
}

/// The result that goes along with a message of [`crate::http_client`]. Each message of curl belongs to one.
pub fn code_of(message: &str) -> CURLcode {
    // The first that the message begins with, or has in it if there is a star in front.
    const CODES: &[(&str, CURLcode)] = &[
        ("URL rejected: Unsupported", CURLE_UNSUPPORTED_PROTOCOL),
        ("URL rejected", CURLE_URL_MALFORMAT),
        ("The redirect target URL", CURLE_URL_MALFORMAT),
        ("Protocol ", CURLE_UNSUPPORTED_PROTOCOL),
        ("Unsupported proxy scheme", CURLE_COULDNT_CONNECT),
        ("Unsupported proxy syntax", CURLE_COULDNT_RESOLVE_PROXY),
        ("Could not resolve proxy", CURLE_COULDNT_RESOLVE_PROXY),
        ("Could not resolve host", CURLE_COULDNT_RESOLVE_HOST),
        ("*Timeout was reached", CURLE_OPERATION_TIMEDOUT),
        ("Failed to connect to", CURLE_COULDNT_CONNECT),
        ("bind failed", CURLE_INTERFACE_FAILED),
        ("Connection timed out", CURLE_OPERATION_TIMEDOUT),
        ("SSL connection timed out", CURLE_OPERATION_TIMEDOUT),
        ("Proxy CONNECT aborted due", CURLE_OPERATION_TIMEDOUT),
        ("Operation timed out", CURLE_OPERATION_TIMEDOUT),
        ("Operation too slow", CURLE_OPERATION_TIMEDOUT),
        ("Proxy CONNECT aborted", CURLE_COULDNT_CONNECT),
        ("CONNECT tunnel failed", CURLE_COULDNT_CONNECT),
        ("Empty reply", CURLE_GOT_NOTHING),
        ("Failure writing output", CURLE_WRITE_ERROR),
        ("operation aborted by callback", CURLE_ABORTED_BY_CALLBACK),
        ("necessary data rewind", CURLE_SEND_FAIL_REWIND),
        ("Maximum (", CURLE_TOO_MANY_REDIRECTS),
        ("Send failure", CURLE_SEND_ERROR),
        ("Recv failure", CURLE_RECV_ERROR),
        ("OpenSSL SSL_read", CURLE_RECV_ERROR),
        ("Malformed encoding", CURLE_RECV_ERROR),
        ("chunk hex-length", CURLE_RECV_ERROR),
        ("invalid chunk size", CURLE_RECV_ERROR),
        ("Too long line in chunked", CURLE_RECV_ERROR),
        ("Out of memory in chunked", CURLE_RECV_ERROR),
        ("Too large response headers", CURLE_RECV_ERROR),
        ("A response header is longer", CURLE_TOO_LARGE),
        ("Too many response headers", CURLE_TOO_LARGE),
        ("end of response with", CURLE_PARTIAL_FILE),
        ("transfer closed with", CURLE_PARTIAL_FILE),
        ("Received HTTP/0.9", CURLE_UNSUPPORTED_PROTOCOL),
        ("Unsupported HTTP", CURLE_UNSUPPORTED_PROTOCOL),
        ("Invalid Content-Length", CURLE_WEIRD_SERVER_REPLY),
        ("Multiple Location", CURLE_WEIRD_SERVER_REPLY),
        ("NUL byte in header", CURLE_WEIRD_SERVER_REPLY),
        ("Carriage return found", CURLE_WEIRD_SERVER_REPLY),
        ("Header without colon", CURLE_WEIRD_SERVER_REPLY),
        ("Invalid status line", CURLE_WEIRD_SERVER_REPLY),
        ("Unsupported response code", CURLE_UNSUPPORTED_PROTOCOL),
        ("A Transfer-Encoding", CURLE_BAD_CONTENT_ENCODING),
        ("Unsolicited Transfer", CURLE_BAD_CONTENT_ENCODING),
        ("unexpected 101", CURLE_GOT_NOTHING),
        ("error adding trust", CURLE_SSL_CACERT_BADFILE),
        ("could not load PEM", CURLE_SSL_CERTPROBLEM),
        ("unable to set private key", CURLE_SSL_CERTPROBLEM),
        ("SSL certificate", CURLE_PEER_FAILED_VERIFICATION),
        ("SSL: no alternative", CURLE_PEER_FAILED_VERIFICATION),
        ("SSL: certificate subject", CURLE_PEER_FAILED_VERIFICATION),
        ("OpenSSL SSL_connect", CURLE_SSL_CONNECT_ERROR),
        ("TLS connect error", CURLE_SSL_CONNECT_ERROR),
        ("Error in the HTTP2", CURLE_HTTP2),
        ("HTTP/2 stream", CURLE_HTTP2_STREAM),
        ("Invalid HTTP header field", CURLE_HTTP2_STREAM),
        ("[HTTP2]", CURLE_HTTP2_STREAM),
        ("nghttp2", CURLE_HTTP2),
        ("*SOCKS", CURLE_PROXY),
        ("Excessive ", CURLE_PROXY),
        ("No authentication method", CURLE_PROXY),
    ];
    CODES
        .iter()
        .find(|(m, _)| match m.strip_prefix('*') {
            Some(part) => message.contains(part),
            None => message.starts_with(m),
        })
        .map_or(CURLE_RECV_ERROR, |(_, code)| *code)
}
