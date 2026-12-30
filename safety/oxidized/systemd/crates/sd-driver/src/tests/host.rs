use super::*;

#[test]
fn variables() {
    for name in [
        "PIN",
        "PASSWORD",
        "NEWPIN",
        "SYSTEMD_LOG_LEVEL",
        "LISTEN_FDS",
        "LISTEN_PID",
        "WATCHDOG_USEC",
        "INVOCATION_ID",
    ] {
        assert!(is_ours(name.as_ref()), "{name}");
    }
    for name in [
        "",
        "HOME",
        "PINS",
        "PIN_PAD",
        "SOFTHSM2_CONF",
        "OPENSC_CONF",
        "TSS2_LOG",
        "DBUS_SYSTEM_BUS_ADDRESS",
        "LD_LIBRARY_PATH",
    ] {
        assert!(!is_ours(name.as_ref()), "{name}");
    }
}
