use super::super::entries::LoaderType;
use super::*;

fn load(content: &str) -> Config {
    let mut config = Config::default();
    config_defaults_load_from_file(&mut config, content.as_bytes());
    config
}

fn entry(id: &str, kind: LoaderType) -> BootEntry {
    BootEntry::new(kind, xstr8_to_16(id.as_bytes()), |_, _, _| Ok(()))
}

fn u(s: &str) -> Option<CString16> {
    Some(xstr8_to_16(s.as_bytes()))
}

#[test]
fn timeouts() {
    for (value, expected) in [
        ("0", Some(0)),
        ("17", Some(17)),
        ("4294967295", Some(TIMEOUT_MENU_FORCE)),
        ("4294967296", None),
        ("menu-force", Some(TIMEOUT_MENU_FORCE)),
        ("menu-hidden", Some(TIMEOUT_MENU_HIDDEN)),
        ("menu-disabled", Some(TIMEOUT_MENU_DISABLED)),
        ("-1", None),
        ("5s", None),
    ] {
        let config = load(&format!("timeout {value}\n"));
        assert_eq!(config.timeout_sec, expected.unwrap_or(0), "{value}");
        assert_eq!(config.timeout_sec_config, expected.unwrap_or(TIMEOUT_UNSET));
    }
}

#[test]
fn options() {
    let c = load(
        "default Foo\npreferred @SAVED\neditor no\nauto-entries 0\nauto-firmware off\nauto-poweroff t\nauto-reboot y\n\
         beep on\nreboot-for-bitlocker 1\nreboot-on-error false\nsecure-boot-enroll force\nsecure-boot-enroll-action shutdown\n\
         secure-boot-enroll-timeout-sec 3\nconsole-mode max\n",
    );
    assert_eq!(c.entry_default_config, u("Foo"));
    assert_eq!(c.entry_preferred_config, u("@SAVED"));
    assert!(!(c.editor || c.auto_entries || c.auto_firmware), "off");
    assert!(c.auto_poweroff && c.auto_reboot && c.beep, "on");
    assert!(c.reboot_for_bitlocker, "on");
    assert_eq!(c.reboot_on_error, RebootOnError::No);
    assert_eq!(c.secure_boot_enroll, secure_boot_enroll::Force);
    assert_eq!(
        c.secure_boot_enroll_action,
        secure_boot_enroll_action::Shutdown
    );
    assert_eq!(c.secure_boot_enroll_timeout_sec, 3);
    assert_eq!(c.console_mode, CONSOLE_MODE_FIRMWARE_MAX);

    // What is bad changes nothing, and what is unknown is ignored.
    let c =
        load("default @foo\neditor maybe\nconsole-mode 2147483648\nreboot-on-error x\nfoo bar\n");
    assert_eq!(c.entry_default_config, None);
    assert!(c.editor, "still on");
    assert_eq!(c.console_mode, CONSOLE_MODE_KEEP);
    assert_eq!(c.reboot_on_error, RebootOnError::Auto);
}

/// The order in which patterns count.
#[test]
fn default_entry() {
    let new = || {
        let mut c = Config::default();
        for id in ["a", "b", "c", "d"] {
            c.entries.push(entry(id, LoaderType::Linux));
        }
        c
    };
    let select = |mut c: Config| {
        config_select_default_entry(&mut c);
        (c.idx_default, c.idx_default_efivar)
    };
    assert_eq!(select(new()), (0, None));

    let mut c = new();
    c.entry_default_config = u("[b-c]");
    assert_eq!(select(c), (1, None));

    let mut c = new();
    c.entry_default_config = u("b");
    c.entry_default_efivar = u("c");
    assert_eq!(select(c), (2, Some(2)));

    let mut c = new();
    c.entry_default_efivar = u("c");
    c.entry_preferred_config = u("d");
    assert_eq!(select(c), (3, None));

    let mut c = new();
    c.entry_oneshot = u("b");
    c.entry_preferred_efivar = u("d");
    assert_eq!(select(c), (1, None));

    let mut c = new();
    (c.sysfail_occurred, c.entry_sysfail, c.entry_oneshot) = (true, u("c"), u("b"));
    assert_eq!(select(c), (2, None));

    let mut c = new();
    c.entry_default_efivar = u("@saved");
    c.use_saved_entry_efivar = true;
    c.entry_saved = u("d");
    assert_eq!(select(c), (3, Some(3)));

    // No profile but the first, and no tool, unless somebody says so. Without any the user has to choose.
    let mut c = new();
    c.entries[0].profile = 1;
    c.entries[1].kind = LoaderType::Auto;
    assert_eq!(select(c), (2, None));
    let mut c = Config::default();
    c.entries.push(entry("x", LoaderType::Reboot));
    config_select_default_entry(&mut c);
    assert_eq!((c.idx_default, c.timeout_sec), (0, 10));
}

#[test]
fn preferred_needs_tries() {
    let file = |name: &str| {
        let (id, tries) =
            super::super::entries::boot_entry_parse_tries(u!(""), &u(name).unwrap(), u!(".conf"))
                .unwrap();
        let mut e = BootEntry::new(LoaderType::Linux, id, |_, _, _| Ok(()));
        e.tries = Some(tries);
        e
    };
    let mut c = Config::default();
    c.entries = vec![
        entry("x.conf", LoaderType::Linux),
        file("a+0-3.conf"),
        file("b+1.conf"),
    ];
    c.entry_preferred_config = u("a*");
    config_select_default_entry(&mut c);
    assert_eq!(c.idx_default, 0);
    c.entry_default_config = u("a*");
    config_select_default_entry(&mut c);
    assert_eq!(c.idx_default, 1);
    c.entry_preferred_config = u("[ab].conf");
    config_select_default_entry(&mut c);
    assert_eq!(c.idx_default, 2);
}

#[test]
fn keys() {
    let mut c = Config::default();
    assert_eq!(entry_lookup_key(&c, 0, b'1'.into()), None);
    for key in [b'l', 0, b'l', b'w'] {
        let mut e = entry("", LoaderType::Linux);
        e.key = key.into();
        c.entries.push(e);
    }
    let find = |start, key: u8| entry_lookup_key(&c, start, key.into());
    assert_eq!(find(0, b'2'), Some(1));
    assert_eq!(find(0, b'9'), Some(3));
    assert_eq!(find(0, b'0'), None);
    assert_eq!(find(0, 0), None);
    assert_eq!(find(1, b'l'), Some(2));
    assert_eq!(find(3, b'l'), Some(0));
    assert_eq!(find(4, b'w'), Some(3));
    assert_eq!(find(0, b'x'), None);
}
