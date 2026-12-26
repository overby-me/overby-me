use super::*;
use crate::architecture::uname_architecture;
use crate::strv::strv_new;

#[test]
fn escaping_doubles_percent_signs() {
    for (a, b) in [
        ("", ""),
        ("%", "%%"),
        ("foo bar", "foo bar"),
        ("foo%bar", "foo%%bar"),
        ("%%%%%", "%%%%%%%%%%"),
    ] {
        assert_eq!(specifier_escape(a), b);
    }
    assert_eq!(
        specifier_escape_strv(&["foo", "%", "foo%", "%foo", "foo%foo", "quux", "%%%"]),
        ["foo", "%%", "foo%%", "%%foo", "foo%%foo", "quux", "%%%%%%"]
    );
}

fn printf(text: &str, table: &[Specifier]) -> Result<String> {
    specifier_printf(text, usize::MAX, table, None, &())
}

/// Every specifier function that does not need data.
fn all() -> Vec<Specifier<'static>> {
    common_system_specifiers()
        .into_iter()
        .chain(common_creds_specifiers(RuntimeScope::User))
        .chain([Specifier::plain('h', specifier_user_home)])
        .chain(common_tmp_specifiers())
        .collect()
}

#[test]
fn specifiers_are_replaced() {
    let table = [
        Specifier::new('X', specifier_string, "AAAA"),
        Specifier::new('Y', specifier_string, "BBBB"),
        Specifier::new('e', specifier_string, None),
    ];
    assert_eq!(
        printf("xxx a=%X b=%Y e=%e yyy", &table).unwrap(),
        "xxx a=AAAA b=BBBB e= yyy"
    );
    assert_eq!(printf("%%X %é %", &table).unwrap(), "%X %é %");
    assert_eq!(printf("%Z", &table), Err(Errno::EBADSLT));
    assert_eq!(
        specifier_printf("%X", 4, &table, None, &()).unwrap(),
        "AAAA"
    );
    assert_eq!(
        specifier_printf("%X%Z", 3, &table, None, &()),
        Err(Errno::ENAMETOOLONG)
    );
    assert_eq!(
        printf("%a", &all()).unwrap(),
        uname_architecture().to_string()
    );
}

#[test]
fn functions_get_what_the_caller_passes() {
    fn who(
        c: char,
        _: SpecifierData<'_>,
        root: Option<&str>,
        name: &str,
    ) -> Result<Option<String>> {
        Ok(Some(format!("{c}{}{name}", root.unwrap_or_default())))
    }
    assert_eq!(
        specifier_printf("%n!", 100, &[Specifier::plain('n', who)], Some("/r"), "x").unwrap(),
        "n/rx!"
    );
}

#[test]
fn paths_are_resolved() {
    let table = [
        Specifier::new('p', specifier_string, "/dev/fd"),
        Specifier::new('y', specifier_real_path, "/dev/fd"),
        Specifier::new('Y', specifier_real_directory, "/dev/fd"),
        Specifier::new('w', specifier_real_path, "/dev/tty"),
        Specifier::new('W', specifier_real_directory, "/dev/tty"),
    ];
    match printf("p=%p y=%y Y=%Y w=%w W=%W", &table) {
        Err(e) => assert_eq!(e, Errno::ENOENT, "/dev/fd or /dev/tty is missing"),
        Ok(w) => {
            let pid = std::process::id();
            assert_eq!(
                w,
                format!("p=/dev/fd y=/proc/{pid}/fd Y=/proc/{pid} w=/dev/tty W=/dev")
            );
        }
    }

    let missing = [
        Specifier::new('y', specifier_real_path, "/dev/-no-such-file--"),
        Specifier::new('Y', specifier_real_directory, "/dev/-no-such-file--"),
    ];
    assert_eq!(printf("%y", &missing), Err(Errno::ENOENT));
    assert_eq!(printf("%Y", &missing), Err(Errno::ENOENT));
}

/// Runs the test again in a process of its own, where it can change the environment without any
/// other test noticing. Returns true in that process.
fn alone(name: &str) -> bool {
    const MARKER: &str = "SD_BASIC_TEST_ALONE";
    if std::env::var_os(MARKER).is_some() {
        return true;
    }
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    let out = command
        .args(["--exact", &format!("specifier::tests::{name}")])
        .env(MARKER, "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && text.contains("1 passed"), "{text}");
    false
}

#[test]
fn common_specifiers_resolve() {
    for s in all() {
        match (s.specifier, printf(&format!("%{}", s.specifier), &all())) {
            // Files that may be missing in a build environment.
            ('A' | 'B' | 'M' | 'o' | 'w' | 'W', Err(Errno::EUNATCH)) => {}
            ('m', Err(Errno::EUNATCH | Errno::ENOMEDIUM | Errno::ENOPKG)) => {}
            (c, r) => assert!(r.is_ok(), "%{c}: {r:?}"),
        }
    }
    let ids = [
        Specifier::new('a', specifier_uuid, SpecifierData::Id128(Id128::ALLF)),
        Specifier::new('b', specifier_uint64, SpecifierData::U64(u64::MAX)),
    ];
    assert_eq!(
        printf("%a %b", &ids).unwrap(),
        "ffffffff-ffff-ffff-ffff-ffffffffffff 18446744073709551615"
    );
    assert_eq!(
        printf("%U", &common_creds_specifiers(RuntimeScope::Global)),
        Err(Errno::EUNATCH),
        "there is no user in the global scope"
    );
    assert_eq!(
        printf(
            "%u %U %g %G",
            &common_creds_specifiers(RuntimeScope::System)
        )
        .unwrap(),
        "root 0 root 0"
    );
    assert_eq!(strv_new([""]), specifier_escape_strv(&[""]));
}

#[test]
fn missing_fields_are_fine_but_a_missing_file_is_not() {
    if !alone("missing_fields_are_fine_but_a_missing_file_is_not") {
        return;
    }
    let print = |path: &str| {
        // SAFETY: this is the only thread that uses the environment.
        unsafe { std::env::set_var("SYSTEMD_OS_RELEASE", path) };
        let r = printf("%A-%B-%M-%o-%w-%W", &all());
        // SAFETY: as above.
        unsafe { std::env::remove_var("SYSTEMD_OS_RELEASE") };
        r
    };
    assert_eq!(print("/dev/null").as_deref(), Ok("-----"));
    assert_eq!(print("/nosuchfileordirectory"), Err(Errno::EUNATCH));
}
