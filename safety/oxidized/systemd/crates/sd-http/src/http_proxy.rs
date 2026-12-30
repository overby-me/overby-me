//! The proxies that libcurl finds in the environment.

use std::net::IpAddr;

use sd_basic::env_util::getenv;

use crate::http_client::Url;

const DEFAULT_PORT: u16 = 1080;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyKind {
    Http,
    /// The same, spoken to with TLS.
    Https,
    Socks4,
    /// Unlike the one before it resolves names itself.
    Socks4a,
    Socks5,
    /// Likewise.
    Socks5h,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proxy {
    pub kind: ProxyKind,
    pub url: Url,
    /// The `AF_UNIX` socket where it is instead.
    pub path: Option<String>,
}

impl Proxy {
    /// Whether it takes requests, and not only connections.
    pub fn speaks_http(&self) -> bool {
        matches!(self.kind, ProxyKind::Http | ProxyKind::Https)
    }

    /// For messages
    pub fn name(&self) -> &str {
        self.path.as_deref().unwrap_or(&self.url.host)
    }
}

/// Like `10.0.0.0/8`, or a single address.
pub(crate) fn address_matches(token: &str, address: IpAddr) -> bool {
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
pub(crate) fn no_proxy_for(host: &str, no_proxy: &str) -> bool {
    if no_proxy == "*" {
        return true;
    }
    // Only a comma has something behind it.
    let blank = |c| matches!(c, ' ' | '\t');
    let mut end = false;
    let items = no_proxy.split(',').map(|t| t.trim_matches(blank));
    let tokens = items
        .map_while(|t| {
            let token = t.split(blank).next().unwrap_or_default();
            let is_last = std::mem::replace(&mut end, token.len() < t.len());
            (!is_last).then_some(token)
        })
        .filter(|t| !t.is_empty());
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

fn parse_proxy(proxy: &str) -> Result<Proxy, String> {
    let (scheme, rest) = proxy.split_once("://").unwrap_or(("http", proxy));
    let kind = match scheme.to_ascii_lowercase().as_str() {
        "http" => ProxyKind::Http,
        "https" => ProxyKind::Https,
        "socks" | "socks4" => ProxyKind::Socks4,
        "socks4a" => ProxyKind::Socks4a,
        "socks5" => ProxyKind::Socks5,
        "socks5h" => ProxyKind::Socks5h,
        _ => return Err(format!("Unsupported proxy scheme for '{proxy}'")),
    };
    let (address, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let host = address.rsplit_once('@').map_or(address, |(_, a)| a);
    let has_port = host.rsplit_once(']').map_or(host, |(_, p)| p).contains(':');
    let port = match kind {
        _ if has_port => String::new(),
        ProxyKind::Https => ":443".into(),
        _ => format!(":{DEFAULT_PORT}"),
    };
    let url = Url::parse(&format!("http://{address}{port}")).map_err(|e| {
        format!(
            "Unsupported proxy syntax in '{proxy}': {}",
            e.trim_start_matches("URL rejected: ")
        )
    })?;
    let proxy = Proxy {
        kind,
        url,
        path: None,
    };
    let is_path = !proxy.speaks_http() && proxy.url.host == "localhost" && path.len() > 1;
    Ok(Proxy {
        path: is_path.then(|| path.into()),
        ..proxy
    })
}

/// The proxy to use for `url`, if any.
pub fn detect_proxy(url: &Url) -> Result<Option<Proxy>, String> {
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
            // The list ends there, as curl says.
            ("example.com", "a , example.com", true),
            ("example.com", "a example.com", false),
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
        use ProxyKind as K;
        let parse =
            |p| parse_proxy(p).map(|p| (p.kind, p.url.host, p.url.port, p.url.credentials, p.path));
        let ok = |kind, host: &str, port, credentials: Option<&str>, path: Option<&str>| {
            let own = |s: Option<&str>| s.map(str::to_owned);
            Ok((kind, host.to_owned(), port, own(credentials), own(path)))
        };
        assert_eq!(parse("proxy"), ok(K::Http, "proxy", 1080, None, None));
        assert_eq!(
            parse("http://u:p@proxy:3128/"),
            ok(K::Http, "proxy", 3128, Some("u:p"), None)
        );
        assert_eq!(parse("[::1]"), ok(K::Http, "::1", 1080, None, None));
        assert_eq!(
            parse("https://proxy"),
            ok(K::Https, "proxy", 443, None, None)
        );
        assert_eq!(
            parse("SOCKS5://proxy"),
            ok(K::Socks5, "proxy", 1080, None, None)
        );
        assert_eq!(
            parse("socks5h://u%3a@localhost/run/tor/socks"),
            ok(
                K::Socks5h,
                "localhost",
                1080,
                Some("u:"),
                Some("/run/tor/socks")
            )
        );
        assert_eq!(
            parse("socks4a://elsewhere:1/run/x"),
            ok(K::Socks4a, "elsewhere", 1, None, None)
        );
        assert_eq!(
            parse("ftp://proxy"),
            Err("Unsupported proxy scheme for 'ftp://proxy'".into())
        );
        assert_eq!(
            parse("proxy:x").unwrap_err(),
            "Unsupported proxy syntax in 'proxy:x': Port number was not a decimal number between 0 and 65535"
        );
    }
}
