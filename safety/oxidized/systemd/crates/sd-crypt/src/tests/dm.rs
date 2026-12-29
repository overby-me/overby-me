use super::*;

#[test]
fn targets_there_and_back() {
    let targets = [
        Target::new(
            0,
            8,
            "crypt",
            Erased::from(b"aes-cbc-essiv:sha256 00ff 0 7:0 0".to_vec()),
        ),
        Target::new(8, 100, "error", Erased::default()),
        Target::new(108, 1, "linear", Erased::from(b"7:0 1".to_vec())),
    ];
    let mut buffer = Vec::new();
    for t in &targets {
        push_target(&mut buffer, t).unwrap();
        assert!(buffer.len().is_multiple_of(8));
    }
    // Here `next` counts from the target itself, in the kernel's replies from the first one.
    let mut at = 0;
    for _ in &targets {
        let next = at + u32_at(&buffer, at + 20).unwrap() as usize;
        buffer[at + 20..at + 24].copy_from_slice(&(next as u32).to_ne_bytes());
        at = next;
    }
    let back = parse_targets(&buffer, 3).unwrap();
    for (a, b) in targets.iter().zip(&back) {
        assert_eq!((a.start, a.size, &a.kind), (b.start, b.size, &b.kind));
        assert_eq!(a.params, b.params);
    }
    assert!(parse_targets(&buffer, 4).is_none());
    assert!(parse_targets(&buffer[..60], 1).is_none());
}

#[test]
fn targets_that_the_kernel_would_misread() {
    let nul = Target::new(0, 8, "crypt", Erased::from(b"a\0b".to_vec()));
    let long = Target::new(0, 8, "a-name-of-16-char", Erased::default());
    for t in [nul, long] {
        assert_eq!(push_target(&mut Vec::new(), &t), Err(Errno::EINVAL));
    }
}

#[test]
fn versions() {
    let entry = |next: u32, v: [u32; 3], name: &str| {
        let mut b: Vec<u8> = [next, v[0], v[1], v[2]]
            .iter()
            .flat_map(|n| n.to_ne_bytes())
            .collect();
        b.extend(name.bytes());
        b.resize(next.max(32) as usize, 0);
        b
    };
    let list = [
        entry(32, [1, 30, 0], "crypt"),
        entry(0, [1, 13, 0], "verity"),
        entry(0, [9, 9, 9], "behind the last one"),
    ]
    .concat();
    assert_eq!(
        parse_versions(&list),
        [
            ("crypt".to_owned(), [1, 30, 0]),
            ("verity".to_owned(), [1, 13, 0])
        ]
    );
    // It must not go on for ever, or beyond the end.
    assert_eq!(parse_versions(&entry(1000, [1, 2, 3], "x")).len(), 1);
    assert!(parse_versions(&[]).is_empty());
}

#[test]
fn names() {
    let long = "n".repeat(NAME_LEN);
    for bad in ["", "a/b", "a\0b", &long] {
        assert!(Header::named(bad).is_err());
        assert_eq!(check_name(bad), Err(Errno::EINVAL));
    }
    assert_eq!(
        from_nul(&Header::named(&long[1..]).unwrap().name),
        long[1..]
    );
}
