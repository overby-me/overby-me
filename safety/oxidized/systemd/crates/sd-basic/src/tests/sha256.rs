use super::*;

const VECTORS: [(&str, &str); 3] = [
    (
        "abcdefghijklmnopqrstuvwxyz",
        "71c480df93d6ae2f1efad1447c66c9525e316218cf51fc8d9ed832f2daf18b73",
    ),
    (
        "ほげほげあっちょんぶりけ",
        "ce7225683653be3b74861c5a4323b6baf3c3ceb361413ca99e3a5b52c04411bd",
    ),
    (
        "0123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789",
        "9cfe7faff7054298ca87557e15a10262de8d3eee77827417fbdfea1c41b9ec23",
    ),
];

#[test]
fn vectors() {
    for (input, expected) in VECTORS {
        assert_eq!(sha256_direct_hex(input), expected);
        for at in 0..input.len() {
            let mut ctx = Sha256::new();
            ctx.process_bytes(&input.as_bytes()[..at]);
            ctx.process_bytes(&input.as_bytes()[at..]);
            assert_eq!(hexmem(ctx.finish()), expected);
        }
    }
    assert_eq!(
        sha256_direct_hex(""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}

#[test]
fn padding_of_all_lengths() {
    // The digest of the digests of 0 to 199 times "a", from coreutils' sha256sum.
    let mut all = Sha256::new();
    for n in 0..200 {
        all.process_bytes(sha256_direct_hex("a".repeat(n)));
    }
    assert_eq!(
        hexmem(all.finish()),
        "019f2b9f1af27a53a1f046da7e98af2c179f431e4b5bebb000e74040917a4123"
    );
}

#[test]
fn of_a_file() {
    use std::io::Write;
    use std::os::fd::AsFd;
    let (r, w) = nix::unistd::pipe().unwrap();
    std::fs::File::from(w)
        .write_all(VECTORS[0].0.as_bytes())
        .unwrap();
    assert_eq!(
        sha256_fd(r.as_fd(), 26).map(hexmem).as_deref(),
        Ok(VECTORS[0].1)
    );
    let (r, w) = nix::unistd::pipe().unwrap();
    std::fs::File::from(w)
        .write_all(VECTORS[0].0.as_bytes())
        .unwrap();
    assert_eq!(sha256_fd(r.as_fd(), 25), Err(Errno::EFBIG));
}

#[test]
fn parse() {
    let digest = sha256_direct("a");
    assert_eq!(parse_sha256(&hexmem(digest)), Ok(digest));
    assert_eq!(parse_sha256(&hexmem(digest).to_uppercase()), Ok(digest));
    assert_eq!(parse_sha256(&hexmem(digest)[1..]), Err(Errno::EINVAL));
    assert_eq!(
        parse_sha256(&format!("x{}", &hexmem(digest)[1..])),
        Err(Errno::EINVAL)
    );
}
