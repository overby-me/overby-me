use sd_basic::libcrypt_util::hash_password;
use sd_basic::tmpfile_util::mkdtemp_malloc;
use sd_varlink::json::Builder;

use super::*;

fn record(v: Builder) -> UserRecord {
    UserRecord::build(v.string("userName", "foobar")).unwrap()
}

fn secret(passwords: &[&str]) -> UserRecord {
    let secret = Builder::new().strv("password", passwords);
    record(Builder::new().pair("secret", secret))
}

#[test]
fn authenticate() {
    let mut cache = PasswordCache::default();
    let nothing = record(Builder::new());
    let mut check =
        |h: &UserRecord, s: &UserRecord, strict| user_record_authenticate(h, s, &mut cache, strict);

    assert_eq!(check(&nothing, &nothing, false), Ok(false));
    assert_eq!(check(&nothing, &nothing, true), Err(Errno::EKEYREVOKED));

    let Ok(hashed) = hash_password("sesame") else {
        eprintln!("libcrypt is not available, not testing passwords");
        return;
    };
    let privileged = |v: Builder| record(Builder::new().pair("privileged", v));
    let h = privileged(Builder::new().strv("hashedPassword", [&hashed]));
    assert_eq!(check(&h, &secret(&["mellon", "sesame"]), true), Ok(true));
    assert_eq!(check(&h, &secret(&["mellon"]), true), Err(Errno::ENOKEY));

    let key = "cbdefghi-jklnrtuv-cbdefghi-jklnrtuv-cbdefghi-jklnrtuv-cbdefghi-jklnrtuv";
    let recovery_key = Builder::new()
        .string("type", "modhex64")
        .string("hashedPassword", hash_password(key).unwrap().as_str());
    let h =
        privileged(Builder::new().pair("recoveryKey", Value::Array(vec![recovery_key.build()])));
    assert_eq!(
        check(&h, &secret(&[&key.to_uppercase().replace('-', "")]), true),
        Ok(true)
    );
    assert_eq!(check(&h, &secret(&["mellon"]), true), Err(Errno::EREMOTEIO));

    // A key from the keyring does if there is no password, but not in place of a wrong one.
    let h = privileged(Builder::new().strv("hashedPassword", [&hashed]));
    cache.volume_key = Some(Erased::from(vec![1; 64]));
    assert_eq!(
        user_record_authenticate(&h, &nothing, &mut cache, true),
        Ok(true)
    );
    let r = user_record_authenticate(&h, &secret(&["mellon"]), &mut cache, true);
    assert_eq!(r, Err(Errno::ENOKEY));
}

#[test]
fn effective_passwords() {
    let mut cache = PasswordCache::default();
    let mut compile = |v: Builder| {
        user_record_compile_effective_passwords(&record(v), &mut cache).map(|s| s.to_vec())
    };
    let secret = |l: &[&str]| Builder::new().strv("password", l).build();
    assert_eq!(
        compile(Builder::new().pair("secret", secret(&["x"]))),
        Err(Errno::EINVAL)
    );

    let (Ok(a), Ok(b)) = (hash_password("a"), hash_password("b")) else {
        return;
    };
    let privileged = Builder::new().strv("hashedPassword", [&a, &b]).build();
    let v = |l: &[&str]| {
        Builder::new()
            .pair("privileged", privileged.clone())
            .pair("secret", secret(l))
    };
    assert_eq!(
        compile(v(&["b", "a", "c"])),
        Ok(vec!["a".to_owned(), "b".to_owned()])
    );
    assert_eq!(compile(v(&["b", "c"])), Err(Errno::ENOKEY));
}

#[test]
fn identity_file() {
    let dir = mkdtemp_malloc(None).unwrap();
    let fd = open(
        dir.as_str(),
        OFlag::O_RDONLY | OFlag::O_DIRECTORY,
        Mode::empty(),
    )
    .unwrap();
    assert_eq!(read_identity_file(fd.as_fd()), Err(Errno::ENOENT));

    let mut h = record(Builder::new().string("zzz", "last").string("aaa", "first"));
    // To chown() this means no change, which is all that is permitted here.
    h.uid = uid_t::MAX;
    assert_eq!(home_store_embedded_identity(&h, fd.as_fd(), None), Ok(true));
    let text = std::fs::read_to_string(format!("{dir}/.identity")).unwrap();
    // Sorted, and indented with tabs
    assert_eq!(
        text,
        "{\n\t\"aaa\" : \"first\",\n\t\"userName\" : \"foobar\",\n\t\"zzz\" : \"last\"\n}\n"
    );
    let v = read_identity_file(fd.as_fd()).unwrap();
    let embedded = UserRecord::load(&v, L::LOAD_EMBEDDED).unwrap();
    assert_eq!(
        home_store_embedded_identity(&h, fd.as_fd(), Some(&embedded)),
        Ok(false)
    );
    std::fs::write(format!("{dir}/.identity"), "[]").unwrap();
    assert_eq!(read_identity_file(fd.as_fd()), Err(Errno::EINVAL));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn blob_descriptors() {
    let mut v = Builder::new().string("userName", "foobar").build();
    assert!(take_blobs(&mut v).unwrap().is_none());

    // No descriptors, but a field: then all blobs are to be removed.
    json::set_field(
        &mut v,
        HOMEWORK_BLOB_FDMAP_FIELD,
        Value::Object(json::Map::new()),
    )
    .unwrap();
    assert!(take_blobs(&mut v).unwrap().unwrap().is_empty());
    assert!(v.get(HOMEWORK_BLOB_FDMAP_FIELD).is_none());

    let map = Builder::new().integer("avatar", -1).build();
    json::set_field(&mut v, HOMEWORK_BLOB_FDMAP_FIELD, map).unwrap();
    assert_eq!(take_blobs(&mut v).map(drop), Err(Errno::EINVAL));
}
