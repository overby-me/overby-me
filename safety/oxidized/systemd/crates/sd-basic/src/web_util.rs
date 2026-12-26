use crate::string_util::{startswith_set, string_has_cc};
use crate::utf8::ascii_is_valid;

fn rest_is_valid(rest: Option<&str>) -> bool {
    rest.is_some_and(|p| !p.is_empty() && ascii_is_valid(p))
}

pub fn http_url_is_valid(url: &str) -> bool {
    rest_is_valid(startswith_set(url, &["http://", "https://"]))
}

pub fn file_url_is_valid(url: &str) -> bool {
    rest_is_valid(url.strip_prefix("file:/"))
}

pub fn documentation_url_is_valid(url: &str) -> bool {
    http_url_is_valid(url)
        || file_url_is_valid(url)
        || rest_is_valid(startswith_set(url, &["info:", "man:"]))
}

pub fn http_header_valid(header: &str) -> bool {
    ascii_is_valid(header) && !string_has_cc(header, "") && header.contains(':')
}

pub fn http_etag_is_valid(etag: &str) -> bool {
    etag.ends_with('"') && startswith_set(etag, &["\"", "W/\""]).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn documentation_urls_have_a_known_scheme() {
        for url in [
            "https://www.freedesktop.org/wiki/Software/systemd",
            "https://docs.kernel.org/admin-guide/binfmt-misc.html",
            "file:/foo/foo",
            "man:systemd.special(7)",
            "info:bar",
        ] {
            assert!(documentation_url_is_valid(url), "{url}");
        }
        for url in ["foo:", "info:", "", "http://", "man:\u{e4}"] {
            assert!(!documentation_url_is_valid(url), "{url}");
        }
    }

    #[test]
    fn etags_are_quoted() {
        assert!(http_etag_is_valid("\"a\"") && http_etag_is_valid("W/\"a\""));
        assert!(!http_etag_is_valid("a") && !http_etag_is_valid("a\"") && !http_etag_is_valid(""));
        assert!(
            http_header_valid("a: b") && !http_header_valid("a") && !http_header_valid("a: b\n")
        );
    }
}
