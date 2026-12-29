//! test-catalog.c

use std::os::fd::OwnedFd;

use sd_basic::tmpfile_util::mkdtemp_malloc;

use super::*;

const ID: Id128 = Id128::make("0027229ca0644181a76c4e92458afaff");

struct TempDir(String);

impl TempDir {
    fn new() -> Self {
        Self(mkdtemp_malloc(Some("/tmp/test-catalog.XXXXXX")).unwrap())
    }

    fn file(&self, name: &str) -> String {
        format!("{}/{name}", self.0)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn import(contents: &str) -> Result<Catalog> {
    let t = TempDir::new();
    let path = t.file("test");
    std::fs::write(&path, contents).unwrap();
    let mut h = Catalog::new();
    let fd = OwnedFd::from(File::open(&path).unwrap());
    catalog_import_file(&mut h, fd.as_fd(), &path).map(|()| h)
}

fn single_payload(contents: &str) -> String {
    let h = import(contents).unwrap();
    assert_eq!(h.len(), 1);
    String::from_utf8(h[0].clone()).unwrap()
}

#[test]
fn import_invalid() {
    for contents in [
        "xxx",
        "-- 0027229ca0644181a76c4e92458afaff dededededededededededededededede\nSubject: message\n\npayload\n",
        "-- 0027229ca0644181a76c4e92458afaff x\nSubject: message\n",
        // No payload
        "-- 0027229ca0644181a76c4e92458afaff\n",
        "-- 0027229ca0644181a76c4e92458afaff\n\n-- 0027229ca0644181a76c4e92458afafe\nSubject: x\n",
    ] {
        assert_eq!(import(contents), Err(Errno::EINVAL), "{contents}");
    }
    assert_eq!(import("# only a comment\n"), Ok(Catalog::new()));
}

#[test]
fn import_one() {
    let input = "-- 0027229ca0644181a76c4e92458afaff dededededededededededededededed\nSubject: message\n\npayload\n";
    assert_eq!(single_payload(input), "Subject: message\n\npayload\n");
}

#[test]
fn import_merge() {
    const FIRST: &str = "-- 0027229ca0644181a76c4e92458afaff dededededededededededededededed
Subject: message
Defined-By: me

payload

-- 0027229ca0644181a76c4e92458afaff dededededededededededededededed
Subject: override subject
X-Header: hello
";
    const HEADERS: &str =
        "Subject: override subject\nX-Header: hello\nSubject: message\nDefined-By: me\n";

    assert_eq!(
        single_payload(&format!("{FIRST}\noverride payload\n")),
        format!("{HEADERS}\noverride payload\n")
    );
    // Without a body it is the one that was there before.
    assert_eq!(
        single_payload(&format!("{FIRST}\n")),
        format!("{HEADERS}\npayload\n")
    );
}

#[test]
fn file_lang() {
    for (name, lang) in [
        ("systemd.de_DE.catalog", Some("de_DE")),
        ("systemd..catalog", None),
        ("systemd.fr.catalog", Some("fr")),
        ("systemd.fr.catalog.gz", None),
        ("systemd.01234567890123456789012345678901.catalog", None),
        (
            "systemd.0123456789012345678901234567890.catalog",
            Some("0123456789012345678901234567890"),
        ),
        ("/x/y/systemd.catalog", None),
        ("/x/y/systemd.ru_RU.catalog", Some("ru_RU")),
    ] {
        assert_eq!(catalog_file_lang(name), lang, "{name}");
    }
}

/// A database with one item, whose text is outside of the file or does not end in it
#[test]
fn offsets_out_of_bounds() {
    for (item_offset, strings_size) in [(0x40_0000_0000u64, 0), (u64::MAX, 0), (0, 16)] {
        let t = TempDir::new();
        let db = t.file("database");
        let id = Id128::from_bytes([0x42; 16]);
        let mut blob = CATALOG_SIGNATURE.to_vec();
        blob.extend([0; 8]);
        for v in [HEADER_SIZE as u64, 1, ITEM_SIZE as u64] {
            blob.extend(v.to_le_bytes());
        }
        blob.extend(id.bytes);
        blob.extend([0; LANGUAGE_SIZE]);
        blob.extend(item_offset.to_le_bytes());
        blob.extend(vec![0x41; strings_size]);
        std::fs::write(&db, blob).unwrap();

        assert_eq!(catalog_get(&db, id), Err(Errno::ENOENT));
        for oneline in [true, false] {
            let mut out = Vec::new();
            catalog_list(&mut out, &db, oneline).unwrap();
            assert_eq!(out, b"");
        }
    }
}

#[test]
fn refuses_other_files() {
    let t = TempDir::new();
    let db = t.file("database");
    assert_eq!(catalog_get(&db, ID), Err(Errno::ENOENT));
    std::fs::write(&db, "short").unwrap();
    assert_eq!(catalog_get(&db, ID), Err(Errno::EINVAL));
    std::fs::write(&db, [0; 100]).unwrap();
    assert_eq!(catalog_get(&db, ID), Err(Errno::EBADMSG));
}

#[test]
fn update_and_get() {
    let t = TempDir::new();
    let db = t.file("sub/database");

    catalog_update(&db, None, Some(&["/bin/hopefully/with/no/catalog"])).unwrap();
    assert!(!std::path::Path::new(&db).exists());

    let dir = t.file("catalog");
    std::fs::create_dir(&dir).unwrap();
    let entry = |id: Id128, subject: &str| {
        format!("-- {id}\nSubject: {subject}\nDefined-By: us\n\nThe text.\n\n")
    };
    let other = Id128::make("0027229ca0644181a76c4e92458afafe");
    std::fs::write(
        format!("{dir}/a.catalog"),
        entry(ID, "one") + &entry(other, "two"),
    )
    .unwrap();
    std::fs::write(format!("{dir}/a.de.catalog"), entry(ID, "eins")).unwrap();
    catalog_update(&db, None, Some(&[&dir])).unwrap();

    assert_eq!(
        catalog_get(&db, ID).unwrap(),
        b"Subject: one\nDefined-By: us\n\nThe text.\n"
    );
    assert_eq!(catalog_get(&db, Id128::ALLF), Err(Errno::ENOENT));

    // Every message once, no matter in how many languages it is there, in the order of the IDs.
    let mut out = Vec::new();
    catalog_list(&mut out, &db, true).unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        format!("{other} us: two\n{ID} us: one\n")
    );

    let mut out = Vec::new();
    let r = catalog_list_items(
        &mut out,
        &db,
        false,
        &["x", &ID.to_string(), &Id128::ALLF.to_string()],
    );
    assert_eq!(r, Err(Errno::EINVAL));
    assert_eq!(
        String::from_utf8(out).unwrap(),
        format!("-- {ID}\nSubject: one\nDefined-By: us\n\nThe text.\n\n")
    );
}

/// test-strbuf.c
#[test]
fn strings_are_shared() {
    let mut sb = Strbuf::new();
    let mut add = |s: &str| sb.add_string(s.as_bytes());
    let (a, b, c, d, e, f, g, h) = (
        add("waldo"),
        add("foo"),
        add("bar"),
        add("waldo"),
        add("aldo"),
        add("do"),
        add("waldorf"),
        add(""),
    );
    assert_eq!((a, b, c, d, e, f, g, h), (1, 7, 11, 1, 2, 4, 15, 0));
    assert_eq!(sb.buf, b"\0waldo\0foo\0bar\0waldorf\0");
}
