//! `src/login/test-login-tables.c` and `src/login/test-login-shared.c`. The other two need a running logind: TEST-35-LOGIN
//! runs test-session-properties.

use std::rc::Rc;

use sd_basic::login_util::session_id_valid;
use sd_basic::time::USEC_PER_SEC;

use crate::logind::Manager;
use crate::logind_action::{HandleAction, handle_action_lookup};
use crate::logind_button::{button_free, button_new};
use crate::logind_device::{device_attach, device_new};
use crate::logind_inhibit::{InhibitMode, inhibit_what_from_string, inhibit_what_to_string};
use crate::logind_seat::{seat_free, seat_name_is_valid, seat_new};
use crate::logind_session::{KillWhom, SessionClass, SessionState, SessionType};
use crate::logind_user::UserState;

/// `test_table()`, with the names, since these are an interface.
macro_rules! test_table {
    ($type:ident: $($text:literal)+) => {{
        let names: Vec<_> = $type::ALL.iter().map(|v| v.as_str()).collect();
        assert_eq!(names, [$($text),+]);
        for v in $type::ALL {
            assert_eq!($type::from_string(v.as_str()), Some(*v));
        }
        assert_eq!($type::from_string("no-such-name"), None);
    }};
}

#[test]
fn tables() {
    test_table!(HandleAction: "ignore" "poweroff" "reboot" "halt" "kexec" "soft-reboot" "suspend" "hibernate"
        "hybrid-sleep" "suspend-then-hibernate" "sleep" "secure-attention-key" "lock" "factory-reset");
    test_table!(InhibitMode: "block" "block-weak" "delay");
    test_table!(KillWhom: "leader" "all");
    test_table!(SessionClass: "user" "user-early" "user-incomplete" "user-light" "user-early-light" "greeter"
        "lock-screen" "background" "background-light" "manager" "manager-early" "none");
    test_table!(SessionState: "opening" "online" "active" "closing");
    test_table!(SessionType: "unspecified" "tty" "x11" "wayland" "mir" "web");
    test_table!(UserState: "offline" "opening" "lingering" "online" "active" "closing");
}

#[test]
fn sleep_actions_are_called_like_their_operations() {
    let mut n = 0;
    for action in HandleAction::ALL {
        let Some(operation) = handle_action_lookup(*action).and_then(|data| data.sleep_operation)
        else {
            continue;
        };
        assert_eq!(action.as_str(), operation.as_str());
        n += 1;
    }
    assert_eq!(n, 4);
}

/// Timers belong to the manager, so nobody else would stop them.
#[test]
fn button_free_cancels_only_its_own_long_press() {
    let mut m = Manager::empty().unwrap();
    let b = button_new(&mut m, "test-button").unwrap();
    let b2 = button_new(&mut m, "other-button").unwrap();
    let timer = |m: &mut Manager| {
        let handler = Rc::new(|_: &mut Manager, _, _| Ok(()));
        m.daemon
            .event
            .add_time_relative(libc::CLOCK_MONOTONIC, 10 * USEC_PER_SEC, 0, handler)
            .unwrap()
    };
    m.power_key_long_press_event_source = Some((b, timer(&mut m)));
    m.reboot_key_long_press_event_source = Some((b2, timer(&mut m)));

    button_free(&mut m, b);
    assert!(m.power_key_long_press_event_source.is_none());
    assert!(m.reboot_key_long_press_event_source.is_some());
    button_free(&mut m, b2);
    assert!(m.reboot_key_long_press_event_source.is_none());
}

/// Detaching the last device queues the seat again, while it is being freed.
#[test]
fn seat_free_leaves_nothing_in_the_queue() {
    let mut m = Manager::empty().unwrap();
    let s = seat_new(&mut m, "seattest").unwrap();
    let d = device_new(&mut m, "/sys/devices/platform/test-seat-device", false).unwrap();
    device_attach(&mut m, d, s);
    assert!(m.seat_gc_queue.is_empty());
    seat_free(&mut m, s);
    assert!(m.seat_gc_queue.is_empty());
    assert!(m.seats.find("seattest").is_none());
}

#[test]
fn session_ids() {
    for id in ["c1", "1234"] {
        assert!(session_id_valid(id), "{id}");
    }
    for id in ["1-2", "", "\tid"] {
        assert!(!session_id_valid(id), "{id:?}");
    }
}

#[test]
fn seat_names() {
    for (name, valid) in [
        ("seat0", true),
        ("seat-x_1", true),
        ("seat", false),
        ("0seat", false),
        ("seat/0", false),
        ("", false),
    ] {
        assert_eq!(seat_name_is_valid(name), valid, "{name:?}");
    }
}

#[test]
fn inhibit_what() {
    let w = inhibit_what_from_string("sleep:shutdown:idle").unwrap();
    assert_eq!(
        inhibit_what_to_string(w).as_deref(),
        Some("shutdown:sleep:idle")
    );
    assert_eq!(
        inhibit_what_from_string("idle:idle"),
        inhibit_what_from_string("idle")
    );
    assert!(inhibit_what_from_string("sleep:nonsense").is_err());
}
