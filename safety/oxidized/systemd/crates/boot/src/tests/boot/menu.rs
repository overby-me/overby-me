use super::*;

#[test]
fn timeouts() {
    let mut c = Config::default();
    let mut step = |from: u64, inc| {
        c.timeout_sec = from;
        let text = update_timeout_efivar(&mut c, inc).to_string();
        assert_eq!(c.timeout_sec, c.timeout_sec_efivar);
        (c.timeout_sec, text)
    };
    // From the setting of the file to a forced menu, no menu, one second and so on
    for (from, up) in [
        (TIMEOUT_UNSET, TIMEOUT_MENU_FORCE),
        (TIMEOUT_MENU_FORCE, TIMEOUT_MENU_HIDDEN),
        (TIMEOUT_MENU_HIDDEN, 1),
        (TIMEOUT_MENU_DISABLED, 1),
        (1, 2),
        (TIMEOUT_MAX - 1, TIMEOUT_MAX),
        (TIMEOUT_MAX, TIMEOUT_MAX),
    ] {
        assert_eq!(step(from, true).0, up);
    }
    for (from, down) in [
        (TIMEOUT_MAX, TIMEOUT_MAX - 1),
        (2, 1),
        (1, TIMEOUT_MENU_HIDDEN),
        (TIMEOUT_MENU_HIDDEN, TIMEOUT_MENU_FORCE),
        (TIMEOUT_MENU_DISABLED, TIMEOUT_MENU_FORCE),
        (TIMEOUT_MENU_FORCE, TIMEOUT_MENU_FORCE),
        (TIMEOUT_UNSET, TIMEOUT_UNSET),
    ] {
        assert_eq!(step(from, false).0, down);
    }
    assert_eq!(step(4, true).1, "Menu timeout set to 5s.");
}
