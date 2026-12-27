use super::*;

fn parse(input: &[u8], lookup_type: LookupType) -> Result<Context> {
    let mut c = Context::default();
    parse_stdin(&mut c, &mut &input[..], lookup_type)?;
    Ok(c)
}

/// The servers and domains, for a lookup of the ordinary kind.
fn lists(input: &str) -> Result<(Vec<String>, Vec<String>)> {
    parse(input.as_bytes(), LookupType::Regular).map(|c| (c.set_dns, c.set_domain))
}

fn strings(l: &[&str]) -> Vec<String> {
    l.iter().map(|s| s.to_string()).collect()
}

#[track_caller]
fn check(input: &str, dns: &[&str], domain: &[&str]) {
    assert_eq!(lists(input), Ok((strings(dns), strings(domain))));
}

/// Those of TEST-75-RESOLVED.
#[test]
fn integration_test_vectors() {
    // An empty domain clears those that there are.
    check(
        "nameserver 10.0.2.1 10.0.2.2\n",
        &["10.0.2.1", "10.0.2.2"],
        &[""],
    );
    check(
        "nameserver 10.0.2.1 10.0.2.2\ndomain test-domain1.example.com test-domain2.example.com\nsearch test-search-domain.example.com\n",
        &["10.0.2.1", "10.0.2.2"],
        &[
            "test-domain1.example.com",
            "test-domain2.example.com",
            "test-search-domain.example.com",
        ],
    );
    assert_eq!(
        lists("domain test-domain.example.com\n"),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        lists("nameserver 10.0.2.1\nsearch \"unterminated\n"),
        Err(Errno::EINVAL)
    );
}

#[test]
fn lines() {
    let dns = &["192.0.2.53"];
    // The end of a line can be missing, DOS' or a zero byte.
    for input in [
        "nameserver 192.0.2.53",
        "nameserver 192.0.2.53\r\n",
        "nameserver 192.0.2.53\0",
        "  nameserver \t 192.0.2.53  \n",
    ] {
        check(input, dns, &[""]);
    }
    // Other keywords and comments are ignored, and lists that are empty.
    check(
        "# nameserver 1.1.1.1\n;search x\n\noptions edns0\nnameserver\nsearch\nnameserver192.0.2.1\nnameserver 192.0.2.53\n",
        dns,
        &[""],
    );
    check(
        "search \"a.test b.test\" c\\.test\nnameserver 192.0.2.53\n",
        dns,
        &["a.test b.test", "c.test"],
    );
    // Quotes are only known in domains.
    check("nameserver \"192.0.2.53\"\n", &["\"192.0.2.53\""], &[""]);

    assert_eq!(lists(""), Err(Errno::EINVAL));
    let long = vec![b'x'; 2 * LONG_LINE_MAX];
    assert!(parse(&long, LookupType::Regular).is_err_and(|e| e == Errno::ENOBUFS));
}

#[test]
fn lookup_types() {
    let input = b"nameserver 192.0.2.53\n";
    let search = b"nameserver 192.0.2.53\nsearch a.test\n";

    let c = parse(input, LookupType::Exclusive).unwrap();
    assert_eq!(
        (c.set_domain, c.disable_default_route),
        (strings(&["~."]), false)
    );
    let c = parse(search, LookupType::Exclusive).unwrap();
    assert_eq!(c.set_domain, ["a.test", "~."]);
    let c = parse(input, LookupType::Private).unwrap();
    assert_eq!(
        (c.set_domain, c.disable_default_route),
        (strings(&[""]), true)
    );
    let c = parse(search, LookupType::Regular).unwrap();
    assert_eq!(
        (c.set_domain, c.disable_default_route),
        (strings(&["a.test"]), false)
    );
}

/// What does not get as far as looking for the interface.
#[test]
fn arguments() {
    let parse = |args: &[&str]| {
        let argv = ["resolvconf"].iter().chain(args).map(OsString::from);
        let mut c = Context::default();
        resolvconf_parse_argv(argv.collect(), &mut c)
    };
    assert_eq!(parse(&["-u"]), Ok(false));
    assert_eq!(parse(&["-m", "5", "-u"]), Ok(false));
    for bad in [
        &[][..],
        &["eth0"],
        &["-a"],
        &["-a", "eth0", "eth1"],
        &["-I"],
        &["-i", "eth0"],
        &["-V"],
        &["--enable-updates"],
    ] {
        assert_eq!(parse(bad), Err(Errno::EINVAL), "{bad:?}");
    }
    assert_eq!(parse(&["-d", "no-such-interface"]), Err(Errno::ENODEV));
    assert_eq!(parse(&["-f", "-d", "no-such-interface"]), Ok(false));
}
