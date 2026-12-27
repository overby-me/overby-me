//! What test-netlink.c has about callbacks, and more.

use sd_basic::time::USEC_PER_MSEC;
use sd_event::EventLoop;

use super::*;
use crate::linux::{IFF_UP, NLM_F_REQUEST};
use crate::netlink_genl::{CTRL_CMD_DELFAMILY, CTRL_CMD_GETFAMILY, CTRL_CMD_NEWFAMILY};
use crate::netlink_types_genl::*;
use crate::testing::may_change_kernel;
use crate::tests::in_own_network;

const LOOPBACK_IFINDEX: i32 = 1;

struct State {
    event: EventLoop<State>,
    /// What the callbacks have to say.
    log: Vec<String>,
}

impl HasEventLoop for State {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

impl State {
    fn new() -> Self {
        Self {
            event: EventLoop::new().unwrap(),
            log: Vec::new(),
        }
    }

    fn take(&mut self) -> Vec<String> {
        std::mem::take(&mut self.log)
    }

    /// Until nothing happens for this time.
    fn run_until_idle(&mut self, timeout: Usec) {
        while sd_event::run(self, timeout).unwrap() {}
    }
}

type Nl = EventNetlink<State>;

fn open() -> Nl {
    EventNetlink::new(Netlink::open().unwrap())
}

/// A request that has exactly one reply, because it does not ask for an acknowledgement behind that.
fn get_link(nl: &Nl, ifindex: i32) -> Message {
    let mut message = Message::new_link(nl, RTM_GETLINK, ifindex).unwrap();
    message.set_flags(NLM_F_REQUEST).unwrap();
    message
}

/// Logs the error, or the name of the interface.
fn link_handler(name: &'static str) -> ReplyHandler<State> {
    Rc::new(move |m, message| {
        let reply = match message.errno() {
            Err(e) => format!("{e:?}"),
            Ok(()) => message.read_string(IFLA_IFNAME)?,
        };
        m.log.push(format!("{name} {reply}"));
        Ok(())
    })
}

/// Logs the interface, and returns `result`.
fn match_handler(name: &'static str, result: Result<bool>) -> MatchHandler<State> {
    Rc::new(move |m, message| {
        assert!(message.is_broadcast());
        m.log.push(format!(
            "{name} {}",
            message.read_string(IFLA_IFNAME).unwrap()
        ));
        // This is not what the next one gets to see.
        message.enter_container(IFLA_AF_SPEC).unwrap();
        result
    })
}

#[test]
fn event_loop() {
    let mut m = State::new();
    let nl = open();
    nl.attach_event(&mut m, 0).unwrap();
    assert_eq!(nl.attach_event(&mut m, 0), Err(Errno::EBUSY));

    nl.call_async(
        &mut get_link(&nl, LOOPBACK_IFINDEX),
        link_handler("a"),
        0,
        "",
    )
    .unwrap();
    assert_eq!(nl.reply_callback_count(), 1);
    assert_eq!(sd_event::run(&mut m, 0), Ok(true));
    assert_eq!(m.take(), ["a lo"]);
    assert_eq!(nl.reply_callback_count(), 0);

    // The loop does not have the connection anymore.
    nl.call_async(
        &mut get_link(&nl, LOOPBACK_IFINDEX),
        link_handler("a"),
        0,
        "",
    )
    .unwrap();
    nl.detach_event(&mut m);
    assert_eq!(Rc::strong_count(&nl.0), 1);
    assert_eq!(sd_event::run(&mut m, 0), Ok(false));
    nl.attach_event(&mut m, 0).unwrap();
    m.run_until_idle(0);
    assert_eq!(m.take(), ["a lo"]);
    nl.detach_event(&mut m);
}

#[test]
fn call_async() {
    let mut m = State::new();
    let nl = open();
    let slot = nl
        .call_async(
            &mut get_link(&nl, LOOPBACK_IFINDEX),
            link_handler("a"),
            0,
            "hogehoge",
        )
        .unwrap();
    assert_eq!(nl.wait(0), Ok(true));
    assert_eq!(nl.process(&mut m), Ok(true));
    assert_eq!(m.take(), ["a lo"]);
    // Refers to nothing now.
    nl.disconnect(slot);
    assert_eq!(nl.wait(0), Ok(false));
    assert_eq!(nl.process(&mut m), Ok(false));

    // The kernel's error is for the callback, and a failing callback is no error of ours.
    nl.call_async(&mut get_link(&nl, i32::MAX), link_handler("a"), 0, "")
        .unwrap();
    nl.call_async(
        &mut get_link(&nl, LOOPBACK_IFINDEX),
        Rc::new(|_, _| Err(Errno::EIO)),
        0,
        "failing",
    )
    .unwrap();
    assert_eq!(
        (nl.process(&mut m), nl.process(&mut m), nl.process(&mut m)),
        (Ok(true), Ok(true), Ok(false))
    );
    assert_eq!(m.take(), ["a ENODEV"]);

    // A message that was sent is not sent again.
    let mut message = get_link(&nl, LOOPBACK_IFINDEX);
    nl.call(&mut message, 0).unwrap();
    assert_eq!(
        nl.call_async(&mut message, link_handler("a"), 0, ""),
        Err(Errno::EPERM)
    );
    assert_eq!(nl.reply_callback_count(), 0);
}

/// Callbacks are dropped after the reply, when they are disconnected, and with the connection.
#[test]
fn async_destroy_callback() {
    let mut m = State::new();
    let nl = open();
    let t = Rc::new("lo");
    let call = || {
        let object = Rc::clone(&t);
        let handler: ReplyHandler<State> = Rc::new(move |_, message| {
            assert_eq!(message.read_string(IFLA_IFNAME).unwrap(), *object);
            Ok(())
        });
        nl.call_async(&mut get_link(&nl, LOOPBACK_IFINDEX), handler, 0, "")
            .unwrap()
    };

    call();
    assert_eq!(Rc::strong_count(&t), 2);
    assert_eq!(nl.wait(0), Ok(true));
    assert_eq!(nl.process(&mut m), Ok(true));
    assert_eq!(Rc::strong_count(&t), 1);

    let slot = call();
    assert_eq!(Rc::strong_count(&t), 2);
    nl.disconnect(slot);
    assert_eq!(Rc::strong_count(&t), 1);
    // The reply still arrives, for nobody.
    assert_eq!(nl.process(&mut m), Ok(true));

    call();
    assert_eq!(Rc::strong_count(&t), 2);
    drop(nl);
    assert_eq!(Rc::strong_count(&t), 1);
}

#[test]
fn pipe() {
    let mut m = State::new();
    let nl = open();
    nl.call_async(
        &mut get_link(&nl, LOOPBACK_IFINDEX),
        link_handler("1"),
        0,
        "",
    )
    .unwrap();
    nl.call_async(
        &mut get_link(&nl, LOOPBACK_IFINDEX),
        link_handler("2"),
        0,
        "",
    )
    .unwrap();
    while nl.reply_callback_count() > 0 {
        nl.wait(0).unwrap();
        assert_eq!(nl.process(&mut m), Ok(true));
    }
    assert_eq!(m.take(), ["1 lo", "2 lo"]);
}

/// While the replies to several requests are queued, one can still wait for that to another one.
#[test]
fn synchronous_calls_in_between() {
    let mut m = State::new();
    let nl = open();
    nl.call_async(
        &mut get_link(&nl, LOOPBACK_IFINDEX),
        link_handler("a"),
        0,
        "",
    )
    .unwrap();
    let handler = link_handler("b");
    let shared = nl.clone();
    let nested: ReplyHandler<State> = Rc::new(move |m, message| {
        assert_eq!(shared.process(m), Err(Errno::EBUSY));
        let reply = shared
            .call(&mut get_link(&shared, LOOPBACK_IFINDEX), 0)?
            .unwrap();
        m.log
            .push(format!("nested {}", reply.read_string(IFLA_IFNAME)?));
        handler(m, message)
    });
    nl.call_async(&mut get_link(&nl, LOOPBACK_IFINDEX), nested, 0, "")
        .unwrap();
    assert_eq!(
        nl.call(&mut get_link(&nl, i32::MAX), 0).err(),
        Some(Errno::ENODEV)
    );

    // Both are in the queue.
    assert_eq!(
        (nl.get_events(), nl.get_timeout(), nl.wait(0)),
        (0, Some(0), Ok(false))
    );
    assert_eq!(
        (nl.process(&mut m), nl.process(&mut m)),
        (Ok(true), Ok(true))
    );
    assert_eq!((nl.get_events(), nl.get_timeout()), (libc::POLLIN, None));
    assert_eq!(m.take(), ["a lo", "nested lo", "b lo"]);
}

#[test]
fn timeout() {
    let mut m = State::new();
    let nl = open();
    nl.attach_event(&mut m, 0).unwrap();

    // There are no replies to these.
    let call = |name, timeout| {
        let slot = nl
            .call_async(
                &mut get_link(&nl, LOOPBACK_IFINDEX),
                link_handler(name),
                timeout,
                "",
            )
            .unwrap();
        let Slot::Reply(serial) = slot.0 else {
            unreachable!()
        };
        nl.ignore_serial(serial, 0).unwrap();
        slot
    };
    let start = now(libc::CLOCK_MONOTONIC);
    call("long", 100 * USEC_PER_MSEC);
    call("short", 1);
    let cancelled = call("cancelled", 1);
    let never = call("never", USEC_INFINITY);
    assert_eq!(nl.reply_callback_count(), 4);
    nl.disconnect(cancelled);
    while nl.reply_callback_count() > 1 {
        sd_event::run(&mut m, USEC_INFINITY).unwrap();
    }
    assert_eq!(m.take(), ["short ETIMEDOUT", "long ETIMEDOUT"]);
    assert!(now(libc::CLOCK_MONOTONIC) >= start + 100 * USEC_PER_MSEC);
    assert_eq!(nl.get_timeout(), None);
    nl.disconnect(never);

    // A connection without a loop finds out when it is asked, and until then waits no longer than that.
    nl.detach_event(&mut m);
    call("waiting", 20 * USEC_PER_MSEC);
    while nl.process(&mut m).unwrap() {}
    assert_eq!(m.take(), [""; 0]);
    assert_eq!(nl.wait(USEC_INFINITY), Ok(false));
    assert_eq!(nl.process(&mut m), Ok(true));
    assert_eq!(m.take(), ["waiting ETIMEDOUT"]);
}

#[test]
fn ignored_serials() {
    let mut m = State::new();
    let nl = open();
    assert_eq!(nl.ignore_serial(0, 0), Err(Errno::EINVAL));

    // Replies that did not arrive yet are ignored once.
    let serial = nl.send(&mut get_link(&nl, LOOPBACK_IFINDEX)).unwrap();
    nl.ignore_serial(serial, 0).unwrap();
    assert_eq!(nl.process(&mut m), Ok(false));
    assert!(nl.0.nl.0.ignored_serials.borrow().is_empty());
    assert_eq!(nl.read(serial, 1).err(), Some(Errno::ETIMEDOUT));

    // This is forgotten after the timeout.
    let serial = nl.send(&mut get_link(&nl, LOOPBACK_IFINDEX)).unwrap();
    nl.ignore_serial(serial, 1).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1));
    assert_eq!(nl.process(&mut m), Ok(true));
    assert_eq!(nl.0.nl.0.ignored_serials.borrow().len(), 0);
}

/// What networkd sends asks for an acknowledgement, which nobody wants after a reply with content.
#[test]
fn acknowledgements_after_replies() {
    let mut m = State::new();
    let nl = open();
    let mut message = Message::new_link(&nl, RTM_GETLINK, LOOPBACK_IFINDEX).unwrap();
    nl.call_async(&mut message, link_handler("a"), 0, "")
        .unwrap();
    assert_eq!(
        (nl.process(&mut m), nl.process(&mut m), nl.process(&mut m)),
        (Ok(true), Ok(true), Ok(false))
    );
    assert_eq!(m.take(), ["a lo"]);
}

/// The number of a request must not be that of one that is outstanding.
#[test]
fn serials_are_not_reused() {
    let mut m = State::new();
    let nl = open();
    nl.call_async(
        &mut get_link(&nl, LOOPBACK_IFINDEX),
        link_handler("callback"),
        0,
        "",
    )
    .unwrap();
    let used = nl.0.nl.0.serial.get().checked_sub(1).unwrap_or(u32::MAX);
    let next = if used == u32::MAX { 1 } else { used + 1 };
    nl.0.nl.0.serial.set(used);
    assert_eq!(nl.send(&mut get_link(&nl, LOOPBACK_IFINDEX)), Ok(next));
    // Now one of the replies is in the queue.
    nl.read(next, 0).unwrap();
    nl.0.nl.0.serial.set(used);
    assert_eq!(nl.send(&mut get_link(&nl, LOOPBACK_IFINDEX)), Ok(next));
    while nl.process(&mut m).unwrap() {}
    assert_eq!(m.take(), ["callback lo"]);

    // 0 is for notifications.
    nl.0.nl.0.serial.set(u32::MAX);
    assert_eq!(nl.send(&mut get_link(&nl, LOOPBACK_IFINDEX)), Ok(u32::MAX));
    assert_eq!(nl.send(&mut get_link(&nl, LOOPBACK_IFINDEX)), Ok(1));
}

#[test]
fn add_match() {
    let nl = open();
    let refs = || {
        nl.0.nl
            .0
            .broadcast_group_refs
            .borrow()
            .get(&RTNLGRP_LINK)
            .copied()
    };
    let handler = || match_handler("", Ok(true));
    let s1 = nl.add_match(RTM_NEWLINK, handler(), "").unwrap();
    let s2 = nl.add_match(RTM_NEWLINK, handler(), "").unwrap();
    let s3 = nl.add_match(RTM_DELLINK, handler(), "").unwrap();
    assert_eq!(refs(), Some(3));
    nl.disconnect(s1);
    nl.disconnect(s1);
    nl.disconnect(s2);
    assert_eq!(refs(), Some(1));
    nl.disconnect(s3);
    assert_eq!(refs(), None);
    assert_eq!(
        nl.add_match(RTM_GETLINK, handler(), ""),
        Err(Errno::EOPNOTSUPP)
    );

    // There are as many groups as the kernel knows, and we stay in none if one of them fails.
    assert!(
        nl.add_match_internal(&[RTNLGRP_LINK, 100_000], RTM_NEWLINK, 0, handler(), "")
            .is_err()
    );
    assert_eq!(
        (refs(), nl.0.nl.0.broadcast_group_refs.borrow().len()),
        (None, 0)
    );
}

fn set_loopback(nl: &Nl, up: bool) {
    let mut message = Message::new_link(nl, RTM_SETLINK, LOOPBACK_IFINDEX).unwrap();
    message
        .link_set_flags(if up { IFF_UP } else { 0 }, IFF_UP)
        .unwrap();
    nl.call(&mut message, 0).unwrap();
}

#[test]
fn matches() {
    if !in_own_network("netlink_event::tests::matches") {
        return;
    }
    let mut m = State::new();
    let nl = open();
    nl.attach_event(&mut m, 0).unwrap();
    let configuring = open();

    nl.add_match(RTM_NEWLINK, match_handler("first", Ok(true)), "")
        .unwrap();
    let last = nl
        .add_match(RTM_NEWLINK, match_handler("last", Ok(true)), "")
        .unwrap();
    // These have another type or group.
    let other: MatchHandler<State> = Rc::new(|m, _| {
        m.log.push("other".into());
        Ok(true)
    });
    nl.add_match(RTM_DELLINK, other.clone(), "").unwrap();
    nl.add_match(RTM_DELNEIGH, other.clone(), "").unwrap();
    nl.add_match_internal(&[RTNLGRP_TC], RTM_NEWLINK, 0, other, "")
        .unwrap();
    let mut run = |up| {
        set_loopback(&configuring, up);
        m.run_until_idle(0);
        m.take()
    };
    assert_eq!(run(true), ["last lo"]);
    nl.disconnect(last);
    let false_1 = nl
        .add_match(RTM_NEWLINK, match_handler("false 1", Ok(false)), "")
        .unwrap();
    let false_2 = nl
        .add_match(RTM_NEWLINK, match_handler("false 2", Ok(false)), "")
        .unwrap();
    // The one that is added last comes first, and goes on to the next with false only.
    assert_eq!(run(false), ["false 2 lo", "false 1 lo", "first lo"]);
    nl.disconnect(false_1);
    nl.disconnect(false_2);
    nl.add_match(RTM_NEWLINK, match_handler("last", Ok(true)), "")
        .unwrap();
    assert_eq!(run(true), ["last lo"]);
    let failing = nl
        .add_match(
            RTM_NEWLINK,
            match_handler("failing", Err(Errno::EIO)),
            "failing",
        )
        .unwrap();
    assert_eq!(run(false), ["failing lo"]);
    nl.disconnect(failing);

    // One callback may disconnect another, and add one, which is not for the current message.
    let gone = nl
        .add_match(RTM_NEWLINK, match_handler("gone", Ok(true)), "")
        .unwrap();
    let shared = nl.clone();
    let handler: MatchHandler<State> = Rc::new(move |m, _| {
        m.log.push("disconnecting".into());
        shared.disconnect(gone);
        shared
            .add_match(RTM_NEWLINK, match_handler("new", Ok(true)), "")
            .map(|_| false)
    });
    nl.add_match(RTM_NEWLINK, handler, "").unwrap();
    assert_eq!(run(true), ["disconnecting", "last lo"]);
    assert_eq!(run(false), ["new lo"]);
    nl.detach_event(&mut m);
}

/// A dump of nothing.
#[test]
fn empty_dump() {
    if !in_own_network("netlink_event::tests::empty_dump") {
        return;
    }
    let mut m = State::new();
    let nl = open();
    let mut message = Message::new_addr(&nl, RTM_GETADDR, 0, libc::AF_UNSPEC).unwrap();
    message.set_request_dump(true).unwrap();
    let handler: ReplyHandler<State> = Rc::new(|m, message| {
        assert_eq!(
            (message.errno(), message.is_error(), message.max_attribute()),
            (Ok(()), false, 0)
        );
        m.log.push("done".into());
        Ok(())
    });
    nl.call_async(&mut message, handler, 0, "").unwrap();
    assert_eq!(nl.wait(USEC_INFINITY), Ok(true));
    assert_eq!(nl.process(&mut m), Ok(true));
    assert_eq!(m.take(), ["done"]);
}

#[test]
fn genl() {
    let mut m = State::new();
    let genl: Nl = EventNetlink::new(Netlink::open_genl().unwrap());
    genl.attach_event(&mut m, 0).unwrap();

    let shared = genl.clone();
    // Families may come and go while this runs.
    let handler: MatchHandler<State> = Rc::new(move |_, message| {
        assert_eq!(
            shared.genl_message_get_family_name(message).as_deref(),
            Ok(CTRL_GENL_NAME)
        );
        let cmd = shared.genl_message_get_command(message)?;
        if matches!(cmd, CTRL_CMD_NEWFAMILY | CTRL_CMD_DELFAMILY) {
            message.read_string(CTRL_ATTR_FAMILY_NAME).unwrap();
            message.read_u16(CTRL_ATTR_FAMILY_ID).unwrap();
        }
        Ok(false)
    });
    let add =
        |family, group| genl.genl_add_match(family, group, 0, handler.clone(), "genl-ctrl-notify");
    add(CTRL_GENL_NAME, "notify").unwrap();
    assert_eq!(add(CTRL_GENL_NAME, "no-such-group"), Err(Errno::ENOENT));
    if may_change_kernel() {
        assert_eq!(add("should-not-exist", "notify"), Err(Errno::EOPNOTSUPP));
    }
    assert_eq!(
        open().genl_add_match(CTRL_GENL_NAME, "notify", 0, handler.clone(), ""),
        Err(Errno::EINVAL)
    );

    let family_handler: ReplyHandler<State> = Rc::new(|m, message| {
        m.log.push(message.read_string(CTRL_ATTR_FAMILY_NAME)?);
        Ok(())
    });
    let mut message = genl
        .genl_message_new(CTRL_GENL_NAME, CTRL_CMD_GETFAMILY)
        .unwrap();
    message
        .append_string(CTRL_ATTR_FAMILY_NAME, CTRL_GENL_NAME)
        .unwrap();
    genl.call_async(&mut message, family_handler, 0, "")
        .unwrap();
    m.run_until_idle(10 * USEC_PER_MSEC);
    assert_eq!(m.take(), [CTRL_GENL_NAME]);
    genl.detach_event(&mut m);
}
