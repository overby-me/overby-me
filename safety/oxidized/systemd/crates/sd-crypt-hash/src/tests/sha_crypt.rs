use super::*;

/// The examples of the specification by Ulrich Drepper.
#[test]
fn specification() {
    for (setting, password, expected) in [
        (
            "$5$saltstring",
            "Hello world!",
            "$5$saltstring$5B8vYYiY.CVt1RlTTf8KbXBH3hsxY/GNooZaBBGWEc5",
        ),
        (
            "$5$rounds=10000$saltstringsaltstring",
            "Hello world!",
            "$5$rounds=10000$saltstringsaltst$3xv.VbSHBb41AL9AvLeujZkZRBAwqFMz2.opqey6IcA",
        ),
        (
            "$6$saltstring",
            "Hello world!",
            "$6$saltstring$svn8UoSVapNtMuq1ukKS4tPQd8iKwSMHWjl/O817G3uBnIFNjnQJuesI68u4OTLiBFdcbYEdFCoEOfaS35inz1",
        ),
    ] {
        let method = if setting.starts_with("$5$") {
            crypt_sha256
        } else {
            crypt_sha512
        };
        assert_eq!(
            method(password.as_bytes(), setting).as_deref(),
            Ok(expected)
        );
    }
}

#[test]
fn rounds() {
    for (setting, expected) in [
        ("salt$", Ok((None, "salt$"))),
        ("rounds=1000$", Ok((Some(1000), ""))),
        ("rounds=5000$a", Ok((Some(5000), "a"))),
        ("rounds=999999999$a", Ok((Some(999_999_999), "a"))),
        ("rounds=999$a", Err(Errno::EINVAL)),
        ("rounds=1000000000$a", Err(Errno::EINVAL)),
        ("rounds=99999999999999999999999$a", Err(Errno::EINVAL)),
        ("rounds=01000$a", Err(Errno::EINVAL)),
        ("rounds=+1000$a", Err(Errno::EINVAL)),
        ("rounds=1000", Err(Errno::EINVAL)),
        ("rounds=$a", Err(Errno::EINVAL)),
    ] {
        assert_eq!(parse_rounds(setting), expected, "{setting}");
    }
}

#[test]
fn salts() {
    let random: Vec<u8> = (1..=15).collect();
    assert_eq!(gensalt("$6$", 0, &random).unwrap(), "$6$/6k.2IU/5UE08g.1");
    let with_rounds = gensalt("$5$", 7, &random).unwrap();
    assert_eq!(with_rounds, "$5$rounds=1000$/6k.2IU/5UE08g.1");
    assert_eq!(gensalt_md5(0, &random).unwrap(), "$1$/6k.2IU/");
    assert_eq!(gensalt_md5(1, &random), Err(Errno::EINVAL));
    assert_eq!(gensalt("$6$", 0, &random[..2]), Err(Errno::EINVAL));
}
