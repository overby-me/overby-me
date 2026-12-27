//! The proxies that libcurl finds in the environment. HTTP proxies only.

use std::net::IpAddr;

use sd_basic::env_util::getenv;

use crate::http_client::Url;

const DEFAULT_PORT: u16 = 1080;

/// Like `10.0.0.0/8`, or a single address.
fn address_matches(token: &str, address: IpAddr) -> bool {
    let (network, bits) = match token.split_once('/') {
        Some((n, b)) => (n, b.parse::<u32>().ok()),
        None => (token, Some(0)),
    };
    let (Ok(network), Some(bits)) = (network.parse::<IpAddr>(), bits) else {
        return false;
    };
    let (a, b, width) = match (address, network) {
        (IpAddr::V4(a), IpAddr::V4(b)) => (u128::from(a.to_bits()), u128::from(b.to_bits()), 32),
        (IpAddr::V6(a), IpAddr::V6(b)) => (a.to_bits(), b.to_bits(), 128),
        _ => return false,
    };
    let bits = if bits == 0 { width } else { bits };
    bits <= width && (a ^ b) >> (width - bits) == 0
}

/// Whether `$no_proxy` says that there shall not be one for this host.
fn no_proxy_for(host: &str, no_proxy: &str) -> bool {
    if no_proxy == "*" {
        return true;
    }
    let tokens = no_proxy.split([',', ' ', '\t']).filter(|t| !t.is_empty());
    if let Ok(address) = host.parse::<IpAddr>() {
        return tokens.into_iter().any(|t| address_matches(t, address));
    }
    let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    tokens.into_iter().any(|t| {
        let t = t.strip_suffix('.').unwrap_or(t);
        let t = t.strip_prefix('.').unwrap_or(t).to_ascii_lowercase();
        host.strip_suffix(&t)
            .is_some_and(|rest| rest.is_empty() || !t.is_empty() && rest.ends_with('.'))
    })
}

fn parse_proxy(proxy: &str) -> Result<Url, String> {
    let address = match proxy.split_once("://") {
        Some(("http", rest)) => rest,
        Some(_) => return Err(format!("Unsupported proxy scheme for '{proxy}'")),
        None => proxy,
    };
    let address = address.split('/').next().unwrap_or_default();
    let host = address.rsplit_once('@').map_or(address, |(_, a)| a);
    let has_port = host.rsplit_once(']').map_or(host, |(_, p)| p).contains(':');
    let port = if has_port {
        String::new()
    } else {
        format!(":{DEFAULT_PORT}")
    };
    Url::parse(&format!("http://{address}{port}")).map_err(|e| {
        format!(
            "Unsupported proxy syntax in '{proxy}': {}",
            e.trim_start_matches("URL rejected: ")
        )
    })
}

/// The proxy to use for `url`, if any.
pub fn detect_proxy(url: &Url) -> Result<Option<Url>, String> {
    let env = |names: &[&str]| {
        names
            .iter()
            .find_map(|n| getenv(n))
            .filter(|v| !v.is_empty())
    };
    // $HTTP_PROXY can come from an HTTP header in CGI programs, thus nobody looks at it.
    let names: &[&str] = if url.tls {
        &["https_proxy", "HTTPS_PROXY"]
    } else {
        &["http_proxy"]
    };
    let Some(proxy) = env(names).or_else(|| env(&["all_proxy", "ALL_PROXY"])) else {
        return Ok(None);
    };
    if env(&["no_proxy", "NO_PROXY"]).is_some_and(|n| no_proxy_for(&url.host, &n)) {
        return Ok(None);
    }
    parse_proxy(&proxy).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exceptions() {
        for (host, no_proxy, expected) in [
            ("example.com", "example.com", true),
            ("www.example.com", "foo, .example.com", true),
            ("WWW.Example.com.", "example.com.", true),
            ("nonexample.com", "example.com", false),
            ("example.com", "www.example.com", false),
            ("anything", "*", true),
            ("10.1.2.3", "10.0.0.0/8", true),
            ("11.1.2.3", "10.0.0.0/8", false),
            ("10.1.2.3", "10.1.2.3", true),
            ("10.1.2.3", "3", false),
            ("::1", "::1/128", true),
            ("fe80::1", "fe80::/10", true),
            ("::1", "127.0.0.1", false),
        ] {
            assert_eq!(no_proxy_for(host, no_proxy), expected, "{host} {no_proxy}");
        }
    }

    #[test]
    fn addresses() {
        let parse = |p| parse_proxy(p).map(|u| (u.host, u.port, u.credentials));
        assert_eq!(parse("proxy"), Ok(("proxy".into(), 1080, None)));
        assert_eq!(
            parse("http://u:p@proxy:3128/"),
            Ok(("proxy".into(), 3128, Some("u:p".into())))
        );
        assert_eq!(parse("[::1]"), Ok(("::1".into(), 1080, None)));
        assert_eq!(
            parse("socks5://proxy"),
            Err("Unsupported proxy scheme for 'socks5://proxy'".into())
        );
        assert_eq!(
            parse("proxy:x").unwrap_err(),
            "Unsupported proxy syntax in 'proxy:x': Port number was not a decimal number between 0 and 65535"
        );
    }
}
