use sd_basic::Errno;
use sd_basic::id128::sd_id128_get_machine;
use sd_shared::crypto_util::{Pkey, dlopen_libcrypto, openssl_pubkey_from_pem};
use sd_userdb::user_record::REBALANCE_WEIGHT_UNSET;
use sd_userdb::{
    GroupRecord, UserRecord, UserRecordLoadFlags as L, UserRecordMask as M, UserStorage,
};
use sd_varlink::json::{self, FormatFlags, ParseFlags, Value};

use super::*;

fn parse(text: &str) -> Value {
    json::parse(text, ParseFlags::empty()).unwrap()
}

fn record(text: &str) -> UserRecord {
    UserRecord::build(parse(text)).unwrap()
}

fn with_machine_id(text: &str) -> Value {
    parse(&text.replace("MID", &sd_id128_get_machine().unwrap().to_string()))
}

#[test]
fn names() {
    for good in ["foo", "foo-bar", "lennart", "systemd", "nobody1"] {
        assert!(suitable_user_name(good), "{good}");
    }
    for bad in [
        "",
        "root",
        "nobody",
        "_foo",
        "systemd-homed",
        "foo bar",
        "4711",
        "foo/bar",
    ] {
        assert!(!suitable_user_name(bad), "{bad}");
    }

    for (realm, good) in [
        ("example.com", true),
        ("a", true),
        ("Example.com", true),
        ("example.com.", false),
        (".", false),
        ("", false),
        ("foo..bar", false),
    ] {
        assert_eq!(suitable_realm(realm), Ok(good), "{realm}");
    }

    assert_eq!(split_user_name_realm("foo"), Ok(("foo".into(), None)));
    assert_eq!(
        split_user_name_realm("foo@bar.org"),
        Ok(("foo".into(), Some("bar.org".into())))
    );
    for bad in ["foo@", "@bar", "root", "foo@bar@baz."] {
        assert_eq!(split_user_name_realm(bad), Err(Errno::EINVAL), "{bad}");
    }

    assert!(suitable_image_path("/home/foo.home"));
    for bad in ["", "/", "foo", "//"] {
        assert!(!suitable_image_path(bad), "{bad}");
    }
}

/// The record and the key of `testcase_sign()` in TEST-46-HOMED, signed by upstream's homed.
#[test]
fn signature_of_upstream() {
    if dlopen_libcrypto(sd_basic::log::LOG_DEBUG).is_err() {
        eprintln!("No libcrypto, nothing tested.");
        return;
    }
    let mut ur = record(
        r#"{
    "userName" : "signtest",
    "storage" : "directory",
    "disposition" : "regular",
    "privileged" : {
        "hashedPassword" : [
            "$y$j9T$I5Wxfm.fyg.RRWlgWw.rI1$gnQqGtbpPexqxZJkWMq8FxQi5Swc.CWeKtM8LwvEUB6"
        ]
    },
    "enforcePasswordPolicy" : false,
    "lastChangeUSec" : 1740677608017608,
    "lastPasswordChangeUSec" : 1740677608017608,
    "signature" : [
        {
            "data" : "Gl4wtc0sMjVnsH6FQwG/0M+x0nLI5cvvdtSSCttUu1gNtXqYn0UI4wZi/7zX35ERht6XHWDlP4d6V8HiAst4Dg==",
            "key" : "-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEA6uvVaP1vh7O6nIbiOcvyIHRl4ihYSs0R7ctxtz2Zu7E=\n-----END PUBLIC KEY-----\n"
        }
    ],
    "secret" : {
        "password" : [
            "test"
        ]
    }
}"#,
    );
    let key = openssl_pubkey_from_pem(
        b"-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEA6uvVaP1vh7O6nIbiOcvyIHRl4ihYSs0R7ctxtz2Zu7E=\n-----END PUBLIC KEY-----\n",
    )
    .unwrap();
    assert_eq!(
        user_record_verify(&ur, &key),
        Ok(UserRecordSignature::SignedExclusive)
    );
    assert_eq!(user_record_has_signature(&ur), Ok(true));

    // The password is right as well.
    let secret = ur.clone_with(L::EXTRACT_SECRET).unwrap();
    assert_eq!(user_record_test_password(&ur, &secret), Ok(()));
    user_record_set_password(&mut ur, &["wrong".into()], false).unwrap();
    assert_eq!(user_record_test_password(&ur, &ur), Err(Errno::ENOKEY));

    // What is not signed can change, and nothing else.
    assert_eq!(
        user_record_verify(&ur, &key),
        Ok(UserRecordSignature::SignedExclusive)
    );
    json::set_field(&mut ur.json, "realName", "x".into()).unwrap();
    assert_eq!(
        user_record_verify(&ur, &key),
        Ok(UserRecordSignature::Foreign)
    );
}

#[test]
fn signing() {
    if dlopen_libcrypto(sd_basic::log::LOG_DEBUG).is_err() {
        eprintln!("No libcrypto, nothing tested.");
        return;
    }
    let (ours, others) = (
        Pkey::generate_ed25519().unwrap(),
        Pkey::generate_ed25519().unwrap(),
    );
    let ur = record(r#"{"userName":"foo","realName":"Foo","perMachine":[{"matchMachineId":"x"}]}"#);
    assert_eq!(user_record_has_signature(&ur), Ok(false));
    assert_eq!(
        user_record_verify(&ur, &ours),
        Ok(UserRecordSignature::Unsigned)
    );

    let mut signed = user_record_sign(&ur, &ours).unwrap();
    assert_eq!(
        user_record_verify(&signed, &ours),
        Ok(UserRecordSignature::SignedExclusive)
    );
    assert_eq!(
        user_record_verify(&signed, &others),
        Ok(UserRecordSignature::Foreign)
    );

    let second = user_record_sign(&ur, &others).unwrap().json["signature"][0].clone();
    let mut both = signed.json["signature"].clone();
    json::append_array(&mut both, second).unwrap();
    json::set_field(&mut signed.json, "signature", both).unwrap();
    for key in [&ours, &others] {
        assert_eq!(
            user_record_verify(&signed, key),
            Ok(UserRecordSignature::Signed)
        );
    }
}

#[test]
fn reconcile() {
    use UserReconcile::*;
    use UserReconcileMode::*;
    let r = |change: &str, name: &str| {
        let mut text = format!(r#"{{"userName":"foo","realName":"{name}"{change}}}"#);
        text = text.replace(",}", "}");
        record(&text)
    };
    let mut host = r(r#","lastChangeUSec":5"#, "Host");
    json::set_field(
        &mut host.json,
        "binding",
        with_machine_id(r#"{"MID":{"uid":4711}}"#),
    )
    .unwrap();
    let host = UserRecord::build(host.json).unwrap();

    let won = |embedded: &UserRecord, mode| {
        user_record_reconcile(&host, embedded, mode)
            .map(|(won, r)| (won, r.real_name.unwrap(), r.uid))
    };
    for mode in [Any, RequireNewer, RequireNewerOrEqual] {
        for older in ["", r#","lastChangeUSec":4"#] {
            assert_eq!(
                won(&r(older, "Embedded"), mode),
                Ok((HostWon, "Host".into(), 4711))
            );
        }
    }

    // The binding is taken over.
    let newer = r(r#","lastChangeUSec":6"#, "Embedded");
    for mode in [Any, RequireNewer] {
        assert_eq!(
            won(&newer, mode),
            Ok((EmbeddedWon, "Embedded".into(), 4711))
        );
    }
    assert_eq!(won(&newer, RequireNewerOrEqual), Err(Errno::ESTALE));

    let same = r(r#","lastChangeUSec":5"#, "Host");
    for mode in [Any, RequireNewerOrEqual] {
        assert_eq!(won(&same, mode), Ok((Identical, "Host".into(), 4711)));
    }
    assert_eq!(won(&same, RequireNewer), Err(Errno::ESTALE));
    let different = r(r#","lastChangeUSec":5"#, "Embedded");
    assert_eq!(
        won(&different, RequireNewer),
        Ok((HostWon, "Host".into(), 4711))
    );

    let secret = r(r#","secret":{"password":["x"]}"#, "Embedded");
    assert_eq!(won(&secret, Any), Err(Errno::EINVAL));
    assert_eq!(
        won(&record(r#"{"userName":"bar"}"#), Any),
        Err(Errno::EREMCHG)
    );
}

#[test]
fn synthesize_and_bind() {
    let mut h = UserRecord::new();
    let ip = "/home/foo.homedir";
    user_record_synthesize(
        &mut h,
        "foo",
        Some("example.org"),
        ip,
        UserStorage::Directory,
        60001,
        60001,
    )
    .unwrap();
    assert_eq!(
        h.json,
        with_machine_id(
            r#"{"userName":"foo","realm":"example.org","disposition":"regular","binding":{"MID":{
                "imagePath":"/home/foo.homedir","homeDirectory":"/home/foo","storage":"directory","uid":60001,"gid":60001}}}"#
        )
    );
    // The fields say the same as the text.
    let loaded = UserRecord::build(h.json.clone()).unwrap();
    assert_eq!(h.user_name_and_realm(), loaded.user_name_and_realm());
    assert_eq!(
        (h.uid, h.gid(), h.storage),
        (loaded.uid, loaded.gid(), loaded.storage)
    );
    assert_eq!(h.image_path(), Some(ip));

    let mut g = GroupRecord::new();
    group_record_synthesize(&mut g, &h).unwrap();
    assert_eq!(
        g.json,
        with_machine_id(
            r#"{"groupName":"foo","realm":"example.org","description":"Primary Group of User foo","binding":{"MID":{"gid":60001}},
                "status":{"MID":{"service":"io.systemd.Home"}}}"#
        )
    );

    user_record_add_binding(
        &mut h,
        &UserBinding {
            uid: 60002,
            file_system_type: Some("ext4"),
            luks_volume_key_size: 32,
            ..UserBinding::default()
        },
    )
    .unwrap();
    assert_eq!(
        h.json["binding"],
        with_machine_id(
            r#"{"MID":{"imagePath":"/home/foo.homedir","homeDirectory":"/home/foo","storage":"directory","gid":60001,
                "blobDirectory":"/var/cache/systemd/home/foo","luksVolumeKeySize":32,"fileSystemType":"ext4","uid":60002}}"#
        )
    );
    assert_eq!(
        (h.uid, h.file_system_type.as_deref()),
        (60002, Some("ext4"))
    );
}

#[test]
fn per_machine_settings() {
    let mut h = record(r#"{"userName":"foo"}"#);
    user_record_set_disk_size(&mut h, 4711).unwrap();
    let ours = with_machine_id(r#"[{"matchMachineId":["MID"],"diskSize":4711}]"#);
    assert_eq!(h.json["perMachine"], ours);

    // Goes to the same entry. An explicit null is not the same as no setting.
    user_record_set_rebalance_weight(&mut h, REBALANCE_WEIGHT_UNSET).unwrap();
    assert_eq!(
        h.json["perMachine"],
        with_machine_id(r#"[{"matchMachineId":["MID"],"diskSize":4711,"rebalanceWeight":null}]"#)
    );

    // A later entry that is not only about us overrides ours, so a new one is needed.
    let mut h = UserRecord::build(with_machine_id(
        r#"{"userName":"foo","perMachine":[{"matchMachineId":"MID","diskSize":1},{"matchMachineId":["MID","00000000000000000000000000000001"]}]}"#,
    ))
    .unwrap();
    user_record_set_disk_size(&mut h, 2).unwrap();
    assert_eq!(h.json["perMachine"].as_array().unwrap().len(), 3);
    assert_eq!(UserRecord::build(h.json.clone()).unwrap().disk_size, 2);

    let mut h = UserRecord::build(with_machine_id(
        r#"{"userName":"foo","passwordChangeNow":true,"perMachine":[{"matchMachineId":"MID","passwordChangeNow":true},
            {"matchMachineId":"MID","passwordChangeNow":true,"niceLevel":3}]}"#,
    ))
    .unwrap();
    user_record_set_password_change_now(&mut h, None).unwrap();
    assert_eq!(
        h.json,
        with_machine_id(
            r#"{"userName":"foo","perMachine":[{"matchMachineId":"MID","niceLevel":3}]}"#
        )
    );
}

#[test]
fn secrets() {
    let mut h = record(r#"{"userName":"foo"}"#);
    let strv = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();

    user_record_set_password(&mut h, &strv(&["a", "b", "a"]), false).unwrap();
    assert_eq!(h.password, strv(&["a", "b"]));
    assert!(h.mask.contains(M::SECRET));
    user_record_set_password(&mut h, &strv(&["c", "b"]), true).unwrap();
    assert_eq!(h.password, strv(&["c", "b", "a"]));
    assert_eq!(h.json["secret"], parse(r#"{"password":["c","b","a"]}"#));

    let mut other = UserRecord::new();
    user_record_set_token_pin(&mut other, &strv(&["123"]), false).unwrap();
    user_record_set_fido2_user_presence_permitted(&mut other, Some(true)).unwrap();
    user_record_merge_secret(&mut h, &other).unwrap();
    assert_eq!(
        h.json["secret"],
        parse(r#"{"password":["c","b","a"],"tokenPin":["123"],"fido2UserPresencePermitted":true}"#)
    );
    assert_eq!(h.fido2_user_presence_permitted, Some(true));

    // Nothing is left of a section without contents.
    user_record_set_fido2_user_presence_permitted(&mut h, None).unwrap();
    user_record_set_token_pin(&mut h, &[], false).unwrap();
    user_record_set_password(&mut h, &[], false).unwrap();
    assert!(!h.mask.contains(M::SECRET));
    user_record_set_pkcs11_protected_authentication_path_permitted(&mut h, None).unwrap();
    assert_eq!(h.json, parse(r#"{"userName":"foo"}"#));
}

#[test]
fn nothing_sensitive_in_the_log() {
    let log = |text: &str| format_record_for_log(&parse(text), FormatFlags::empty()).unwrap();
    for text in [
        r#"{"userName":"foo","realName":"x","secret":{"password":["geheim"]}}"#,
        r#"{"userName":"foo","privileged":{"hashedPassword":["geheim"]}}"#,
        r#"{"userName":"foo","realName":"geheim"}"#,
    ] {
        assert_eq!(log(text), r#""<sensitive data>""#);
    }
    assert_eq!(
        log(r#"{"userName":"foo","secret":{"password":["geheim"]}}"#),
        r#"{"userName":"foo","secret":"<sensitive data>"}"#
    );
    let harmless = r#"{"userName":"foo","uid":60001,"secret":{}}"#;
    assert_eq!(log(harmless), harmless);
}

#[test]
fn erased_when_dropped() {
    let mut v = parse(r#"{"password":["abc"],"x":{"y":"z"},"n":1}"#);
    erase_json(&mut v);
    assert_eq!(v["password"][0], "\0\0\0");
    assert_eq!(v["x"]["y"], "\0");
    assert_eq!(v["n"], 1);
}

#[test]
fn recovery_keys() {
    // From test-recovery-key.c
    let key = "cdefghij-cdefghij-cdefghij-cdefghij-cdefghij-cdefghij-cdefghij-cdefghij";
    let mut h = record(r#"{"userName":"foo"}"#);
    let mut secret = UserRecord::new();
    user_record_set_password(&mut secret, &[key.replace('-', "").to_uppercase()], false).unwrap();
    assert_eq!(
        user_record_test_recovery_key(&h, &secret),
        Err(Errno::ENXIO)
    );

    let Ok(hashed) = sd_basic::libcrypt_util::hash_password(key) else {
        eprintln!("No libcrypt, nothing tested.");
        return;
    };
    h.recovery_key.push(sd_userdb::user_record::RecoveryKey {
        kind: Some("modhex64".into()),
        hashed_password: Some(hashed),
    });
    assert_eq!(user_record_test_recovery_key(&h, &secret), Ok(()));
    h.recovery_key[0].kind = Some("other".into());
    assert_eq!(
        user_record_test_recovery_key(&h, &secret),
        Err(Errno::ENOKEY)
    );
}

#[test]
fn counters() {
    let mut h =
        record(r#"{"userName":"foo","rateLimitIntervalUSec":3600000000,"rateLimitBurst":3}"#);
    for expected in [true, true, true, false, false] {
        assert_eq!(user_record_ratelimit(&mut h), Ok(expected));
    }
    assert_eq!(h.ratelimit_count, 3);

    for i in 1..3 {
        user_record_bad_authentication(&mut h).unwrap();
        assert_eq!(h.bad_authentication_counter, i);
    }
    h.good_authentication_counter = u64::MAX - 1;
    user_record_good_authentication(&mut h).unwrap();
    assert_eq!(h.good_authentication_counter, u64::MAX - 1);

    let loaded = UserRecord::build(h.json.clone()).unwrap();
    assert_eq!(loaded.bad_authentication_counter, 2);
    assert_eq!(loaded.ratelimit_begin_usec, h.ratelimit_begin_usec);

    // A clock that goes back.
    h.last_change_usec = u64::MAX - 1;
    assert_eq!(
        user_record_update_last_changed(&mut h, false),
        Err(Errno::ECHRNG)
    );
}

#[test]
fn supported() {
    let check = |text: &str| user_record_is_supported(&record(text)).map_err(|e| e.message);
    assert_eq!(check(r#"{"userName":"foo","storage":"luks"}"#), Ok(()));
    for (text, message) in [
        (
            r#"{"userName":"foo","disposition":"system"}"#,
            "Cannot manage anything but regular users.",
        ),
        (
            r#"{"userName":"foo","storage":"classic"}"#,
            "User record has storage type this service cannot manage.",
        ),
        (
            r#"{"userName":"foo","uid":4711,"gid":4712}"#,
            "User record has to have matching UID/GID fields.",
        ),
        (
            r#"{"userName":"foo","service":"foo.bar"}"#,
            "Not accepted with service not matching io.systemd.Home.",
        ),
        (
            r#"{"userName":"foo","__systemd_homework_internal_blob_fdmap":{}}"#,
            "User record contains unsafe internal fields.",
        ),
    ] {
        assert_eq!(check(text), Err(message.to_owned()));
    }
}

#[test]
fn blob_manifest() {
    let file = |contents: &str| {
        sd_basic::memfd_util::memfd_new_and_seal_string(None, contents)
            .inspect(|fd| {
                nix::unistd::lseek(fd, 0, nix::unistd::Whence::SeekSet).unwrap();
            })
            .unwrap()
    };
    let mut blobs = BlobFds::new();
    blobs.insert("avatar".into(), file("test"));
    let mut h = record(r#"{"userName":"foo"}"#);
    user_record_ensure_blob_manifest(&mut h, &blobs).unwrap();
    assert_eq!(
        h.json["blobManifest"],
        parse(r#"{"avatar":"9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"}"#)
    );
    // Now it exists, and has to be about these files.
    user_record_ensure_blob_manifest(&mut h, &blobs).unwrap();
    blobs.insert("other".into(), file(""));
    assert_eq!(
        user_record_ensure_blob_manifest(&mut h, &blobs),
        Err((Errno::EINVAL, None))
    );

    let mut h = record(r#"{"userName":"foo"}"#);
    let mut blobs = BlobFds::new();
    let big = sd_basic::memfd_util::memfd_new(None).unwrap();
    nix::unistd::ftruncate(&big, 64 * 1024 * 1024 + 1).unwrap();
    blobs.insert("big".into(), big);
    assert_eq!(
        user_record_ensure_blob_manifest(&mut h, &blobs),
        Err((Errno::EFBIG, Some("big".into())))
    );
}
