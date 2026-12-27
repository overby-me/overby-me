use super::*;
use crate::hexdecoct::base64mem_full;
use crate::tmpfile_util::mkdtemp_malloc;

#[path = "in_child.rs"]
mod in_child;
use in_child::in_child;

/// SAFETY: only called in a child process without other threads.
fn setenv(name: &str, value: &str) {
    unsafe { std::env::set_var(name, value) };
}

struct Dir(String);

impl Dir {
    fn new() -> Self {
        Self(mkdtemp_malloc(None).unwrap())
    }

    fn write(&self, name: &str, contents: impl AsRef<[u8]>) {
        std::fs::write(format!("{}/{name}", self.0), contents).unwrap();
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn read_strings() {
    in_child(|| {
        let tmp = Dir::new();
        let names = ["foo", "bar"];
        let mut values = [None, None];
        // SAFETY: this process has no other thread.
        unsafe { std::env::remove_var("CREDENTIALS_DIRECTORY") };
        assert_eq!(read_credential_strings_many(names, &mut values), Ok(false));
        assert_eq!(read_credential("foo"), Err(Errno::ENXIO));
        setenv("CREDENTIALS_DIRECTORY", &tmp.0);
        assert_eq!(read_credential_strings_many(names, &mut values), Ok(false));
        assert_eq!(values, [None, None]);
        tmp.write("bar", "piff");
        assert_eq!(read_credential_strings_many(names, &mut values), Ok(false));
        assert_eq!(values, [None, Some("piff".to_owned())]);
        tmp.write("bar", "paff");
        tmp.write("foo", "knurz");
        assert_eq!(read_credential_strings_many(names, &mut values), Ok(true));
        assert_eq!(values, [Some("knurz".to_owned()), Some("paff".to_owned())]);
        tmp.write("bazz", b"x\0y");
        tmp.write("bar", "");
        assert_eq!(
            read_credential_strings_many(["bazz", "bar"], &mut values),
            Err(Errno::EBADMSG)
        );
        assert_eq!(values, [Some("knurz".to_owned()), Some(String::new())]);

        tmp.write("yes", "yes");
        assert_eq!(
            (read_credential_bool("yes"), read_credential_bool("missing")),
            (Ok(true), Ok(false))
        );
        tmp.write("passwd.plaintext-password.joe", "secret");
        assert_eq!(
            get_credential_user_password("joe"),
            Ok(("secret".to_owned(), false))
        );
        tmp.write("passwd.hashed-password.joe", "$6$");
        assert_eq!(
            get_credential_user_password("joe"),
            Ok(("$6$".to_owned(), true))
        );
    });
}

#[test]
fn read_with_decryption() {
    in_child(|| {
        let (plain, encrypted) = (Dir::new(), Dir::new());
        setenv("CREDENTIALS_DIRECTORY", &plain.0);
        setenv("ENCRYPTED_CREDENTIALS_DIRECTORY", &encrypted.0);
        assert_eq!(read_credential_with_decryption("missing"), Ok(None));
        encrypted.write("foo", "!");
        assert_eq!(read_credential_with_decryption("foo"), Err(Errno::EINVAL));
        for line_break in [None, Some(79)] {
            encrypted.write(
                "foo",
                base64mem_full(vec![0; CREDENTIAL_ENCRYPTED_SIZE_MAX + 1], line_break),
            );
            assert_eq!(read_credential_with_decryption("foo"), Err(Errno::E2BIG));
        }
        // The other one takes precedence, and is not decoded.
        plain.write("foo", "Zm9v");
        assert_eq!(
            read_credential_with_decryption("foo"),
            Ok(Some(b"Zm9v".to_vec()))
        );
        assert_eq!(
            read_credential_with_decryption_string("foo"),
            Ok(Some("Zm9v".to_owned()))
        );
        plain.write("foo", b"foo\0bar\n");
        assert_eq!(
            read_credential_with_decryption("foo"),
            Ok(Some(b"foo\0bar\n".to_vec()))
        );
        assert_eq!(
            read_credential_with_decryption_string("foo"),
            Err(Errno::EBADMSG)
        );
        plain.write("foo", b"foo\xff");
        assert_eq!(
            read_credential_with_decryption_string("foo"),
            Ok(Some("foo\u{fffd}".to_owned()))
        );
        assert_eq!(read_credential_with_decryption("a/b"), Err(Errno::EINVAL));
    });
}

#[test]
fn names() {
    let too_long = "x".repeat(NAME_MAX + 1);
    for name in ["", ".", "..", "foo/bar", &too_long] {
        assert!(
            !credential_name_valid(name) && !credential_glob_valid(name),
            "{name}"
        );
    }
    let long = &too_long[1..];
    assert!(credential_name_valid("foo") && credential_name_valid(long));
    for glob in ["foo", "foo*", "x*", "*", long, &format!("{}*", &long[1..])] {
        assert!(credential_glob_valid(glob), "{glob}");
    }
    for glob in ["?", "*a", "a?", "a[abc]", "a**"] {
        assert!(!credential_glob_valid(glob), "{glob}");
    }
}

fn encrypt(key: Id128, uid: libc::uid_t, input: &[u8]) -> Result<Vec<u8>> {
    let flags = CredentialFlags::ALLOW_NULL;
    encrypt_credential_and_warn(
        key,
        Some("foo"),
        USEC_INFINITY,
        USEC_INFINITY,
        uid,
        input,
        flags,
    )
}

fn decrypt(name: &str, uid: libc::uid_t, input: &[u8]) -> Result<Vec<u8>> {
    decrypt_credential_and_warn(
        Some(name),
        USEC_INFINITY,
        uid,
        input,
        CredentialFlags::ALLOW_NULL,
    )
}

#[test]
fn encrypt_and_decrypt() {
    in_child(|| {
        let d = Dir::new();
        setenv("SYSTEMD_CREDENTIAL_SECRET", &format!("{}/secret", d.0));
        let plaintext = b"this is a super secret string";
        let mut modes = vec![(CRED_AES256_GCM_BY_NULL, UID_INVALID)];
        if sd_id128_get_machine().is_ok() {
            modes.push((CRED_AES256_GCM_BY_HOST, UID_INVALID));
            modes.push((CRED_AES256_GCM_BY_HOST_SCOPED, 0));
        }
        for (mode, uid) in modes {
            let encrypted = encrypt(mode, uid, plaintext).unwrap();
            assert_eq!(encrypted[..16], mode.bytes);
            assert_eq!(decrypt("bar", uid, &encrypted), Err(Errno::EDESTADDRREQ));
            assert_eq!(
                decrypt("foo", uid, &encrypted).as_deref(),
                Ok(&plaintext[..])
            );
            // Everything is authenticated, down to the padding.
            for at in 16..encrypted.len() {
                let mut corrupt = encrypted.clone();
                corrupt[at] ^= 1;
                let r = decrypt("foo", uid, &corrupt);
                assert!(
                    matches!(r, Err(Errno::EBADMSG | Errno::EOPNOTSUPP)),
                    "{at}: {r:?}"
                );
            }
            for len in 0..encrypted.len() {
                assert!(decrypt("foo", uid, &encrypted[..len]).is_err());
            }
            for data in [&b""[..], &[0; 100_000]] {
                assert_eq!(
                    decrypt("foo", uid, &encrypt(mode, uid, data).unwrap()).as_deref(),
                    Ok(data)
                );
            }
            let other_scope = if uid == 0 { UID_INVALID } else { 0 };
            assert_eq!(
                decrypt("foo", other_scope, &encrypted),
                Err(Errno::EMEDIUMTYPE)
            );
        }
        for tpm2 in [
            CRED_AES256_GCM_BY_TPM2_HMAC,
            CRED_AUTO_TPM2,
            CRED_AUTO_HOST_AND_TPM2,
        ] {
            assert_eq!(
                encrypt(tpm2, UID_INVALID, plaintext).unwrap_err(),
                Errno::EOPNOTSUPP
            );
        }
        assert_eq!(
            encrypt(Id128::ALLF, UID_INVALID, plaintext),
            Err(Errno::EINVAL)
        );
        assert_eq!(
            encrypt(CRED_AES256_GCM_BY_HOST_SCOPED, UID_INVALID, plaintext),
            Err(Errno::EINVAL)
        );
    });
}

#[test]
fn validity() {
    let encrypt = |timestamp, not_after| {
        let flags = CredentialFlags::ALLOW_NULL;
        encrypt_credential_and_warn(
            CRED_AUTO_INITRD,
            None,
            timestamp,
            not_after,
            UID_INVALID,
            b"x",
            flags,
        )
    };
    assert_eq!(encrypt(5, 5), Err(Errno::EINVAL));
    let data = encrypt(5, 10).unwrap();
    let decrypt =
        |at, flags| decrypt_credential_and_warn(Some("any"), at, UID_INVALID, &data, flags);
    let allow = CredentialFlags::ALLOW_NULL;
    assert_eq!(decrypt(7, allow), Ok(b"x".to_vec()));
    assert_eq!(decrypt(1, allow), Ok(b"x".to_vec()));
    assert_eq!(decrypt(11, allow), Err(Errno::ESTALE));
    assert_eq!(
        decrypt(7, CredentialFlags::REFUSE_NULL),
        Err(Errno::EHWPOISON)
    );
}

/// Made by upstream's systemd-creds: `encrypt --with-key=null --name=foo --timestamp=@1 --not-after=@2 - -`.
#[test]
fn from_upstream() {
    let data = unbase64mem("BYRp2vb1QySABUnaD46i+yAAAAABAAAADAAAABAAAAAeOwUBJ36VuQEKdZwAAAAAjz5Egj+rwbGS0Mrfdnn/eiHhXIscVJOiAfIuGsnflSdfy5pSQjbDg3RJyGKXMWMDzRVduw==").unwrap();
    let decrypt = |at| {
        decrypt_credential_and_warn(
            Some("foo"),
            at,
            UID_INVALID,
            &data,
            CredentialFlags::ALLOW_NULL,
        )
    };
    assert_eq!(decrypt(1_500_000), Ok(b"hello world\n".to_vec()));
    assert_eq!(decrypt(3_000_000), Err(Errno::ESTALE));
}

#[test]
fn host_secret() {
    in_child(|| {
        if sd_id128_get_machine().is_err() {
            return;
        }
        let d = Dir::new();
        let path = format!("{}/sub/secret", d.0);
        setenv("SYSTEMD_CREDENTIAL_SECRET", &path);
        let get = |flags| get_credential_host_secret(flags).map(|s| s.to_vec());
        assert_eq!(get(CredentialSecretFlags::empty()), Err(Errno::ENOENT));
        let key = get(CredentialSecretFlags::GENERATE).unwrap();
        assert_eq!(key.len(), CREDENTIAL_HOST_SECRET_SIZE);
        assert_eq!(get(CredentialSecretFlags::GENERATE), Ok(key.clone()));

        use std::os::unix::fs::PermissionsExt;
        let chmod =
            |mode| std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        chmod(0o600);
        assert_eq!(get(CredentialSecretFlags::empty()), Err(Errno::EPERM));
        // The secret of another machine is replaced.
        let mut contents = std::fs::read(&path).unwrap();
        contents[0] ^= 1;
        std::fs::write(&path, contents).unwrap();
        chmod(0o400);
        let new = get(CredentialSecretFlags::GENERATE).unwrap();
        assert_ne!(new, key);
        setenv("SYSTEMD_CREDENTIAL_SECRET", "secret");
        assert_eq!(get(CredentialSecretFlags::GENERATE), Err(Errno::EINVAL));
    });
}

#[test]
fn boot_policy() {
    use CredentialBootPolicy as P;
    assert_eq!(P::from_string("tofu"), Some(P::Tofu));
    for state in 0..8 {
        let [first_boot, have_tpm2, secure_boot] = [1, 2, 4].map(|bit| state & bit != 0);
        let accepts = |policy| {
            credential_boot_policy_accepts_null(policy, first_boot, have_tpm2, secure_boot)
        };
        assert!(!accepts(P::Strict) && accepts(P::Off));
        assert_eq!(accepts(P::Tofu), first_boot || !have_tpm2);
        assert_eq!(accepts(P::Relaxed), !secure_boot || !have_tpm2);
    }
}

#[test]
fn varlink_errors_are_unique() {
    for e in CREDENTIALS_VARLINK_ERROR_TABLE {
        assert_eq!(credentials_varlink_error_by_id(e.id), Some(e));
        assert_eq!(credentials_varlink_error_by_errno(e.error), Some(e));
    }
    assert_eq!(
        credentials_varlink_error_by_errno(Errno::EUCLEAN)
            .unwrap()
            .id,
        "io.systemd.Credentials.PCRsKeptChanging"
    );
    assert_eq!(credentials_varlink_error_by_errno(Errno::EDOM), None);
    assert_eq!(
        credentials_varlink_error_by_id("io.systemd.Credentials.NoSuchError"),
        None
    );
}

#[test]
fn key_types() {
    assert_eq!(
        KEY_TYPES
            .iter()
            .filter(|(id, _)| cred_key_is_valid(*id))
            .count(),
        15
    );
    assert_eq!(
        KEY_TYPES
            .iter()
            .filter(|(id, _)| cred_key_is_auto(*id))
            .count(),
        5
    );
    assert_eq!(
        KEY_TYPES
            .iter()
            .filter(|(id, _)| cred_key_is_scoped(*id))
            .count(),
        6
    );
    assert_eq!(
        KEY_TYPES
            .iter()
            .filter(|(id, _)| cred_key_requires_host(*id))
            .count(),
        11
    );
    assert_eq!(
        KEY_TYPES
            .iter()
            .filter(|(id, _)| cred_key_requires_tpm2(*id))
            .count(),
        14
    );
}

#[test]
fn pick_up() {
    in_child(|| {
        fn table(target_dir: &str) -> [PickUpCredential<'_>; 2] {
            [("network.conf.", ".conf"), ("network.", ".network")].map(
                |(credential_prefix, filename_suffix)| PickUpCredential {
                    credential_prefix,
                    target_dir,
                    filename_suffix,
                },
            )
        }
        // SAFETY: there are no other threads.
        unsafe { std::env::remove_var("CREDENTIALS_DIRECTORY") };
        assert_eq!(pick_up_credentials(&table("/nonexistent")), Ok(()));

        let dir = mkdtemp_malloc(None).unwrap();
        let (credentials, target) = (format!("{dir}/creds"), format!("{dir}/a/b"));
        std::fs::create_dir(&credentials).unwrap();
        for name in ["network.conf.x", "network.y", "other", "network.zz"] {
            std::fs::write(format!("{credentials}/{name}"), name).unwrap();
        }
        setenv("CREDENTIALS_DIRECTORY", &credentials);
        pick_up_credentials(&table(&target)).unwrap();
        let mut files = std::fs::read_dir(&target)
            .unwrap()
            .map(|de| de.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();
        files.sort();
        assert_eq!(files, ["x.conf", "y.network", "zz.network"]);
        assert_eq!(
            std::fs::read_to_string(format!("{target}/x.conf")).unwrap(),
            "network.conf.x"
        );

        // The first one is too long with the suffix, the second is still copied.
        std::fs::write(
            format!("{credentials}/network.{}", "a".repeat(NAME_MAX - 8)),
            "",
        )
        .unwrap();
        std::fs::write(format!("{credentials}/network.b"), "").unwrap();
        std::fs::remove_dir_all(&target).unwrap();
        let mut table = table(&target);
        table[1].filename_suffix = ".longer-network";
        assert_eq!(pick_up_credentials(&table), Err(Errno::EINVAL));
        assert!(
            std::path::Path::new(&target)
                .join("b.longer-network")
                .exists()
        );
        std::fs::remove_dir_all(dir).unwrap();
    });
}
