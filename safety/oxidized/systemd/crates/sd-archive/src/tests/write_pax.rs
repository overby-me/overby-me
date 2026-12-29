use super::*;

#[test]
fn length_of_records() {
    let record = |n: usize| {
        let mut r = Vec::new();
        add(&mut r, "k", &vec![b'v'; n]);
        let text = String::from_utf8(r).unwrap();
        let length: usize = text.split(' ').next().unwrap().parse().unwrap();
        assert_eq!(length, text.len());
        length
    };
    assert_eq!([0, 3, 4, 92, 93, 94].map(record), [5, 8, 9, 98, 99, 101]);
}

#[test]
fn times() {
    let time = |t| {
        let mut r = Vec::new();
        add_time(&mut r, "t", t);
        String::from_utf8(r).unwrap()
    };
    assert_eq!(time((5, 0)), "6 t=5\n");
    assert_eq!(time((-5, 100_000_000)), "9 t=-5.1\n");
    assert_eq!(time((0, 1)), "17 t=0.000000001\n");
}

#[test]
fn names_of_extensions() {
    let name = |n: &str| String::from_utf8(pax_header_name(n.as_bytes())).unwrap();
    assert_eq!(name(""), "PaxHeader/blank");
    assert_eq!(name("./"), "PaxHeader/currentdir");
    assert_eq!(name("//."), "/PaxHeader/rootdir");
    assert_eq!(name("a"), "PaxHeader/a");
    assert_eq!(name("./a/b/"), "./a/PaxHeader/b");
    let long = "x".repeat(200);
    assert_eq!(name(&long), format!("PaxHeader/{}", &long[..87]));
    let sparse = sparse_file_name(b"./a/b");
    assert_eq!(sparse, b"./a/GNUSparseFile.0/b");
}

#[test]
fn numbers_in_fields() {
    let field = |n| {
        let mut f = *b"000000 \0";
        put_number(&mut f, 6, n);
        f
    };
    assert_eq!(&field(0o644), b"000644 \0");
    assert_eq!(&field(0o7_777_777), b"7777777\0");
    assert_eq!(&field(0o77_777_777), b"77777777");
    assert_eq!(field(0o100_000_000), [0x80, 0, 0, 0, 1, 0, 0, 0]);
    assert_eq!(field(-1), [0xFF; 8]);
}

#[test]
fn encodings() {
    assert_eq!(url_encode("a b=%é".as_bytes()), "a%20b%3D%25%C3%A9");
    let encoded = ["", "f", "fo", "foo"].map(|s| base64_encode(s.as_bytes()));
    assert_eq!(encoded, [&b""[..], b"Zg", b"Zm8", b"Zm9v"]);
}
