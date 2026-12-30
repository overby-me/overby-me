//! The unit tests of curl that are about what we have as well: `tests/unit` and `tests/libtest` in `$CURL_TESTS`. The names are those of
//! the tests.

use crate::http_client::{Response, Url, encode_location, percent_decode_bytes};
use crate::http_proxy::{address_matches, no_proxy_for};
use crate::transfer::{Options, SpeedCheck, file_path, same_origin};
use c_tables::{Field, table};

#[path = "../../../sd-tls/src/tests/c_tables.rs"]
mod c_tables;

/// Only what has to do with us, and what is wrong with it
#[derive(Default)]
struct Cases {
    all: usize,
    applied: usize,
    wrong: Vec<String>,
}

impl Cases {
    fn check(&mut self, what: impl std::fmt::Display, right: bool) {
        self.applied += 1;
        if !right {
            self.wrong.push(what.to_string());
        }
    }

    /// `applied` and `all` are how many there are in this version of curl.
    fn done(self, applied: usize, all: usize) {
        assert!(self.wrong.is_empty(), "{:#?}", self.wrong);
        assert_eq!((self.applied, self.all), (applied, all));
    }
}

fn lossy(t: &Field) -> String {
    String::from_utf8_lossy(t.text().unwrap()).into_owned()
}

fn dedotdotify() -> Cases {
    let mut cases = Cases::default();
    for line in table("unit/unit1395.c", "pairs[] = ") {
        cases.all += 1;
        let input = line[0].str();
        // Ours always begins at the root.
        if !input.starts_with('/') {
            continue;
        }
        let expected = line[1]
            .text()
            .map_or(input, |t| std::str::from_utf8(t).unwrap());
        let url = Url::parse("http://h").unwrap();
        let got = Url {
            target: input.into(),
            ..url
        }
        .with_clean_path()
        .target;
        cases.check(format!("{input}: {got}, not {expected}"), got == expected);
    }
    cases
}

/// The last one changes the speed as nothing that has to be measured can.
fn speedcheck() -> Cases {
    let mut cases = Cases {
        all: 6,
        ..Cases::default()
    };
    for (time, limit, speed, expected) in [
        (41, 41, 40, 41),
        (21, 21, 20, 21),
        (60, 60, 40, 60),
        (50, 50, 40, 50),
        (40, 40, 40, 99),
    ] {
        let options = Options {
            low_speed_time: time,
            low_speed_limit: limit,
            ..Options::default()
        };
        let mut check = SpeedCheck::new();
        let start = sd_basic::time::now(libc::CLOCK_MONOTONIC);
        let second = sd_basic::time::USEC_PER_SEC;
        let slow = |n: &u64| check.is_too_slow(start + n * second, n * speed, &options);
        let end = (0..99).find(slow).unwrap_or(99);
        cases.check(
            format!("{time} {limit} {speed}: {end}, not {expected}"),
            end == expected,
        );
    }
    cases
}

fn noproxy() -> Cases {
    let mut cases = Cases::default();
    for name in ["list4[] = ", "list6[] = "] {
        for line in table("unit/unit1614.c", name) {
            let Some(a) = line[0].text() else { continue };
            cases.all += 1;
            let a = std::str::from_utf8(a).unwrap();
            let network = format!("{}/{}", line[1].str(), line[2].other());
            let got = address_matches(&network, a.parse().unwrap());
            cases.check(format!("{a} in {network}"), got == line[3].is_true());
        }
    }
    for line in table("unit/unit1614.c", "noproxy list[] = ") {
        let Some(host) = line[0].text() else { continue };
        cases.all += 1;
        let (host, list) = (std::str::from_utf8(host).unwrap(), line[1].str());
        let got = no_proxy_for(host, list);
        cases.check(format!("{host} in {list}: {got}"), got == line[2].is_true());
    }
    cases
}

/// With an address in front. Two are about addresses that cannot be, which this part of curl does not look at, and one is no URL.
fn parse_port() -> Cases {
    let mut cases = Cases {
        all: 11,
        ..Cases::default()
    };
    for (host, port) in [
        ("[fe80::250:56ff:fea7:da15]", Some(80)),
        ("[fe80::250:56ff:fea7:da15|", None),
        ("[fe80::250:56ff:fea7:da15%25eth3]:80", Some(80)),
        ("[fe80::250:56ff:fea7:da15%25eth3]", Some(80)),
        ("[fe80::250:56ff:fea7:da15]:81", Some(81)),
        ("[fe80::250:56ff:fea7:da15];81", None),
        ("[fe80::250:56ff:fea7:da15]80", None),
        ("[fe80::250:56ff:fea7:da15]:", Some(80)),
        ("[fe80::250:56ff:fea7:da15%eth3]:80", Some(80)),
    ] {
        let url = Url::parse(&format!("http://{host}"));
        cases.check(host, url.ok().map(|u| u.port) == port);
    }
    cases
}

fn ipv4_normalize() -> Cases {
    let mut cases = Cases::default();
    for line in table("unit/unit1675.c", "ipv4_test tests[] = ") {
        cases.all += 1;
        let input = line[0].str();
        let host = Url::parse(&format!("http://{input}/")).ok().map(|u| u.host);
        let right = match line[1].text() {
            Some(t) => host.as_deref() == std::str::from_utf8(t).ok(),
            // Then it may be a name.
            None => host.as_deref().is_none_or(|h| h == input),
        };
        cases.check(format!("{input}: {host:?}"), right);
    }
    cases
}

fn urlencode_str() -> Cases {
    let mut cases = Cases::default();
    for line in table("unit/unit1675.c", "urlencode_test tests[] = ") {
        cases.all += 1;
        let (relative, query) = (line[1].is_true(), line[2].other());
        let input = line[0].text().unwrap();
        // We always begin in front of the query, and with what is not a whole URL.
        if !relative || query == "QUERY_YES" || query == "QUERY_NO" && input.contains(&b'?') {
            continue;
        }
        // One is not UTF-8, which a header with it would not be either after we have read it.
        let Ok(input) = std::str::from_utf8(input) else {
            continue;
        };
        let got = encode_location(input);
        cases.check(format!("{input}: {got}"), got == line[3].str());
    }
    cases
}

fn ipv6_parse() -> Cases {
    let mut cases = Cases::default();
    for line in table("unit/unit1675.c", "ipv6_test tests[] = ") {
        cases.all += 1;
        let input = line[0].str();
        let url = Url::parse(&format!("http://{input}/")).ok();
        let expected = line[1].text().map(|h| {
            let zone = line[2].text().map_or(String::new(), |z| {
                format!("%{}", String::from_utf8_lossy(z))
            });
            let host = String::from_utf8_lossy(h);
            format!("{}{zone}", host.trim_matches(['[', ']']))
        });
        let got = url.map(|u| u.host.replace("%25", "%"));
        cases.check(format!("{input}: {got:?}"), got == expected);
    }
    cases
}

fn parse_file() -> Cases {
    let mut cases = Cases::default();
    for line in table("unit/unit1675.c", "file_test tests[] = ") {
        cases.all += 1;
        let input = line[0].str();
        let got = file_path(input.strip_prefix("file:").unwrap()).ok();
        let expected = line[1].text().filter(|_| line[2].is_true());
        cases.check(format!("{input}: {got:?}"), got.as_deref() == expected);
    }
    cases
}

fn origins() -> Cases {
    let mut cases = Cases::default();
    for line in table("unit/unit1675.c", "origin_test tests[] = ") {
        cases.all += 1;
        let base = Url::parse(line[0].str()).unwrap();
        let part = |n: usize| {
            line[n]
                .text()
                .map(|t| String::from_utf8_lossy(t).into_owned())
        };
        // What is missing is that of the base, except for the port of another scheme.
        let scheme = part(1).unwrap_or_else(|| if base.tls { "https" } else { "http" }.into());
        let host = part(2).unwrap_or_else(|| base.host.clone());
        let port = part(3).or_else(|| part(2).is_none().then(|| base.port.to_string()));
        let port = port.map_or(String::new(), |p| format!(":{p}"));
        let other = Url::parse(&format!("{scheme}://{host}{port}/y")).unwrap();
        let got = same_origin(&base, &other);
        cases.check(
            format!("{} {other:?}", line[0].str()),
            got == line[5].is_true(),
        );
    }
    cases
}

/// Without the fragment, which nobody sends anywhere, and with the port only if it is another one than usual
fn canonical(url: &str) -> String {
    let url = url.split('#').next().unwrap();
    let (scheme, rest) = url.split_once("://").unwrap();
    let (authority, target) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
    let default = if scheme == "https" { ":443" } else { ":80" };
    let (user, host) = authority.rsplit_once('@').unwrap_or(("", authority));
    let user = String::from_utf8_lossy(&percent_decode_bytes(user)).into_owned();
    let host = host.replace("%25", "%");
    format!(
        "{scheme} {user} {} {target}",
        host.strip_suffix(default).unwrap_or(&host)
    )
}

fn written(url: &Url) -> String {
    let scheme = if url.tls { "https" } else { "http" };
    let user = url.credentials.clone().unwrap_or_default();
    // The name of a link is there, unlike in the header Host.
    let zone = url
        .host
        .split_once('%')
        .map_or(String::new(), |(_, z)| format!("%{z}]"));
    let host = url.host_header();
    let host = if zone.is_empty() {
        host
    } else {
        host.replacen(']', &zone, 1)
    };
    format!("{scheme} {user} {host} {}", url.target)
}

/// Whether curl parses the URL of a transfer with these flags, or that of a redirect. The others are for programs that ask for them.
fn is_for_transfers(flags: &str, redirect: bool) -> bool {
    flags.split('|').all(|f| match f {
        "0" | "CURLU_DEFAULT_SCHEME" => true,
        "CURLU_URLENCODE" | "CURLU_ALLOW_SPACE" => redirect,
        _ => false,
    })
}

fn is_http(url: &str) -> bool {
    let scheme = url.split(':').next().unwrap().to_ascii_lowercase();
    scheme == "http" || scheme == "https"
}

/// `get_url_list`: what becomes of a URL
fn urls() -> Cases {
    let mut cases = Cases::default();
    for line in table("libtest/lib1560.c", "get_url_list[] = ") {
        if line[0] == Field::Null {
            continue;
        }
        cases.all += 1;
        let Ok(input) = std::str::from_utf8(line[0].text().unwrap()) else {
            continue;
        };
        let flags = [line[2].other(), line[3].other()];
        let shows_it_otherwise =
            !["0", "CURLU_NO_DEFAULT_PORT", "CURLU_GET_EMPTY"].contains(&flags[1]);
        if !is_http(input) || !is_for_transfers(flags[0], false) || shows_it_otherwise {
            continue;
        }
        // Transfers ask for a query that is empty, and nobody can be called something that is not UTF-8.
        let has_empty_query = input.split('#').next().unwrap().ends_with('?');
        if has_empty_query && flags[1] != "CURLU_GET_EMPTY" || input.contains("%c0") {
            continue;
        }
        let got = Url::parse(input).map(Url::with_clean_path);
        if line[4].other() == "CURLUE_OK" {
            let (got, expected) = (got.as_ref().map(written), canonical(&lossy(&line[1])));
            cases.check(
                format!("{input}: {got:?}, not {expected}"),
                got == Ok(expected),
            );
        } else {
            cases.check(format!("{input}: {got:?}, not an error"), got.is_err());
        }
    }
    cases
}

/// `set_url_list`: where one leads to from another one
fn redirects() -> Cases {
    let mut cases = Cases::default();
    for line in table("libtest/lib1560.c", "set_url_list[] = ") {
        if line[0] == Field::Null {
            continue;
        }
        cases.all += 1;
        let (base, location) = (line[0].str(), line[1].str());
        if !is_http(base) || !is_for_transfers(line[4].other(), true) {
            continue;
        }
        let got = Url::parse(base).and_then(|u| {
            let credentials = u.credentials.clone();
            // They stay on the same server, which is decided by whoever follows.
            u.join(location).map(|n| {
                if same_origin(&u, &n) {
                    Url {
                        credentials: n.credentials.clone().or(credentials),
                        ..n
                    }
                } else {
                    n
                }
            })
        });
        let (got, expected) = (got.as_ref().map(written), canonical(line[2].str()));
        cases.check(
            format!("{base} {location}: {got:?}, not {expected}"),
            got == Ok(expected),
        );
    }
    cases
}

/// `lib517`
fn dates() -> Cases {
    let mut cases = Cases::default();
    for line in table("libtest/lib517.c", "dates[] = ") {
        let Some(date) = line[0].text() else { continue };
        cases.all += 1;
        let date = std::str::from_utf8(date).unwrap();
        let expected = line[1].other().trim_start_matches("(time_t)");
        let expected: i64 = expected.trim_end_matches("LL").parse().unwrap();
        // One line is there again for a time_t of 32 bits.
        if date.contains("2044") && expected == -1 {
            continue;
        }
        let got = crate::date::parse(date).unwrap_or(-1);
        cases.check(format!("{date}: {got}, not {expected}"), got == expected);
    }
    cases
}

fn compareheader() -> Cases {
    let mut cases = Cases::default();
    for line in table("unit/unit1625.c", "check1625 list[] = ") {
        cases.all += 1;
        let (header, name) = (lossy(&line[0]), lossy(&line[1]));
        // Lines are taken apart long before.
        if header.trim_end().contains('\n') {
            continue;
        }
        let (n, value) = header.split_once(':').unwrap();
        let headers = vec![(n.trim().to_owned(), value.trim().to_owned())];
        let response = Response {
            headers,
            ..Response::default()
        };
        let got = response.has_token(name.trim_end_matches(':'), line[2].str());
        cases.check(format!("{header}: {got}"), got == line[3].is_true());
    }
    cases
}

#[test]
#[ignore = "needs $CURL_TESTS"]
fn unit_tests_of_curl() {
    let tests: [(&str, fn() -> Cases, usize, usize); 13] = [
        ("1395", dedotdotify, 62, 106),
        ("1606", speedcheck, 5, 6),
        ("1614", noproxy, 95, 95),
        ("1625", compareheader, 32, 33),
        ("1653", parse_port, 9, 11),
        ("1675, IPv4", ipv4_normalize, 65, 65),
        ("1675, encoding", urlencode_str, 14, 24),
        ("1675, IPv6", ipv6_parse, 5, 5),
        ("1675, files", parse_file, 7, 7),
        ("1675, origins", origins, 9, 9),
        ("1560, URLs", urls, 135, 227),
        ("1560, redirects", redirects, 53, 62),
        ("517", dates, 186, 187),
    ];
    for (name, test, applied, all) in tests {
        println!("{name}: {applied} of {all}");
        test().done(applied, all);
    }
}
