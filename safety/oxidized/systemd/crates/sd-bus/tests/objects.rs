//! test-bus-objects.c: a client and a server at the two ends of a socket. Everything the client gets
//! is compared with what the C library sent in the same test.

use sd_basic::Errno;
use sd_bus::bus_objects::*;
use sd_bus::error::BusResult;
use sd_bus::*;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::rc::Rc;

const TEST: &str = "org.freedesktop.systemd.test";
const VALUE_TEST: &str = "org.freedesktop.systemd.ValueTest";

struct State {
    something: String,
    automatic_string_property: String,
    automatic_integer_property: u32,
    quit: bool,
    objects: Rc<Server>,
}

type Server = ObjectServer<State, Object>;

#[derive(Clone)]
enum Object {
    Test,
    Value(String),
}

fn something_handler(s: &mut State, _: &Object, m: &Message) -> BusResult {
    let x: &str = m.read()?;
    s.something = format!("<<<{x}>>>");
    // Not what the table says.
    assert_eq!(m.reply_method_return(&(4711u32,)), Err(Errno::ENOMSG));
    Ok(m.reply_method_return(&(s.something.as_str(),))?)
}

fn exit_handler(s: &mut State, _: &Object, m: &Message) -> BusResult {
    s.quit = true;
    Ok(m.reply_method_return(&())?)
}

fn value_handler(_: &mut State, o: &Object, reply: &mut Message) -> BusResult {
    let Object::Value(path) = o else {
        return Err(Errno::EINVAL.into());
    };
    Ok(reply.append(format!("object 0x1e, path {path}").as_str())?)
}

fn bus_of(m: &Message) -> BusResult<Bus> {
    Ok(m.bus().ok_or(Errno::ENOTCONN)?)
}

fn notify_test(s: &mut State, _: &Object, m: &Message) -> BusResult {
    let (o, path) = (s.objects.clone(), m.path().unwrap());
    o.emit_properties_changed(s, &bus_of(m)?, path, VALUE_TEST, Some(&["Value"]))?;
    Ok(m.reply_method_return(&())?)
}

fn notify_test2(s: &mut State, _: &Object, m: &Message) -> BusResult {
    let (o, path) = (s.objects.clone(), m.path().unwrap());
    o.emit_properties_changed(s, &bus_of(m)?, path, VALUE_TEST, None)?;
    Ok(m.reply_method_return(&())?)
}

fn emit_interfaces_added(s: &mut State, _: &Object, m: &Message) -> BusResult {
    let o = s.objects.clone();
    o.emit_interfaces_added(s, &bus_of(m)?, "/value/a/x", &[VALUE_TEST])?;
    Ok(m.reply_method_return(&())?)
}

fn emit_interfaces_removed(s: &mut State, _: &Object, m: &Message) -> BusResult {
    s.objects
        .emit_interfaces_removed(&bus_of(m)?, "/value/a/x", &[VALUE_TEST])?;
    Ok(m.reply_method_return(&())?)
}

fn emit_object_added(s: &mut State, _: &Object, m: &Message) -> BusResult {
    let o = s.objects.clone();
    o.emit_object_added(s, &bus_of(m)?, "/value/a/x")?;
    Ok(m.reply_method_return(&())?)
}

fn emit_object_with_manager_added(s: &mut State, _: &Object, m: &Message) -> BusResult {
    let o = s.objects.clone();
    o.emit_object_added(s, &bus_of(m)?, "/value/a")?;
    Ok(m.reply_method_return(&())?)
}

fn emit_object_removed(s: &mut State, _: &Object, m: &Message) -> BusResult {
    let o = s.objects.clone();
    o.emit_object_removed(s, &bus_of(m)?, "/value/a/x")?;
    Ok(m.reply_method_return(&())?)
}

static VTABLE: Vtable<State, Object> = Vtable::new(
    0,
    &[
        Vtable::method(
            "AlterSomething",
            &[("s", "")],
            &[("s", "")],
            something_handler,
            0,
        ),
        Vtable::method("Exit", &[], &[], exit_handler, 0),
        Vtable::writable_property(
            "Something",
            "s",
            |s, _, r| Ok(r.append(&s.something)?),
            |s, _, v| {
                s.something = v.read()?;
                Ok(())
            },
            0,
        ),
        Vtable::writable_property(
            "AutomaticStringProperty",
            "s",
            |s, _, r| Ok(r.append(&s.automatic_string_property)?),
            |s, _, v| {
                s.automatic_string_property = v.read()?;
                Ok(())
            },
            0,
        ),
        Vtable::writable_property(
            "AutomaticIntegerProperty",
            "u",
            |s, _, r| Ok(r.append(&s.automatic_integer_property)?),
            |s, _, v| {
                s.automatic_integer_property = v.read()?;
                Ok(())
            },
            0,
        ),
        Vtable::nop_method("NoOperation", 0),
        Vtable::method("EmitInterfacesAdded", &[], &[], emit_interfaces_added, 0),
        Vtable::method(
            "EmitInterfacesRemoved",
            &[],
            &[],
            emit_interfaces_removed,
            0,
        ),
        Vtable::method("EmitObjectAdded", &[], &[], emit_object_added, 0),
        Vtable::method(
            "EmitObjectWithManagerAdded",
            &[],
            &[],
            emit_object_with_manager_added,
            0,
        ),
        Vtable::method("EmitObjectRemoved", &[], &[], emit_object_removed, 0),
    ],
);

static VTABLE2: Vtable<State, Object> = Vtable::new(
    0,
    &[
        Vtable::method("NotifyTest", &[], &[], notify_test, 0),
        Vtable::method("NotifyTest2", &[], &[], notify_test2, 0),
        Vtable::property(
            "Value",
            "s",
            value_handler,
            SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE,
        ),
        Vtable::property(
            "Value2",
            "s",
            value_handler,
            SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION,
        ),
        Vtable::property("Value3", "s", value_handler, SD_BUS_VTABLE_PROPERTY_CONST),
        Vtable::property("Value4", "s", value_handler, 0),
        Vtable::property(
            "AnExplicitProperty",
            "s",
            value_handler,
            SD_BUS_VTABLE_PROPERTY_EXPLICIT | SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION,
        ),
    ],
);

fn server(fd: OwnedFd) -> BusResult<State> {
    let bus = Bus::new();
    bus.set_fd(fd)?;
    bus.set_server(Id128::make("0123456789abcdef0123456789abcdef"))?;

    let o = Rc::new(Server::new());
    o.add_object_vtable("/foo", TEST, &VTABLE, Object::Test)?;
    o.add_object_vtable(
        "/foo",
        "org.freedesktop.systemd.test2",
        &VTABLE,
        Object::Test,
    )?;
    o.add_fallback_vtable("/value", VALUE_TEST, &VTABLE2, |_, c| {
        Ok(Some(Object::Value(c.path.into())))
    })?;
    o.add_node_enumerator("/value", |_, c| {
        Ok(
            match bus_internal::object_path_startswith("/value", c.path) {
                Some(_) => ["/value/c", "/value/b", "/value/a"]
                    .map(String::from)
                    .into(),
                None => vec![],
            },
        )
    })?;
    o.add_node_enumerator("/value/a", |_, c| {
        Ok(
            match bus_internal::object_path_startswith("/value/a", c.path) {
                Some(_) => ["/value/a/z", "/value/a/x", "/value/a/y"]
                    .map(String::from)
                    .into(),
                None => vec![],
            },
        )
    })?;
    o.add_node_enumerator("/value/b", |_, c| {
        Ok(
            match bus_internal::object_path_startswith("/value/b", c.path) {
                Some(_) => (10..20)
                    .chain((20..30).rev())
                    .map(|i| format!("/value/b/{i}"))
                    .collect(),
                None => vec![],
            },
        )
    })?;
    o.add_object_manager("/value")?;
    o.add_object_manager("/value/a")?;

    let mut s = State {
        something: String::new(),
        automatic_string_property: "dudeldu".into(),
        automatic_integer_property: 4711,
        quit: false,
        objects: o.clone(),
    };
    bus.start()?;
    while !s.quit {
        match bus.process()? {
            Processed::Message(m) => {
                o.dispatch(&mut s, &bus, &m)?;
            }
            Processed::Progress => (),
            Processed::Idle => {
                bus.wait(u64::MAX)?;
            }
        }
    }
    bus.flush_close();
    Ok(s)
}

/// Without what differs from run to run.
fn dump(m: &Message) -> String {
    let s = m.dump(DumpFlags::WITH_HEADER).unwrap();
    let (a, rest) = s.split_once("Timestamp=\"").unwrap();
    let (_, b) = rest.split_once('"').unwrap();
    format!("{a}Timestamp=\"...\"{b}")
}

fn client(fd: OwnedFd) -> BusResult<String> {
    let bus = Bus::new();
    bus.set_fd(fd)?;
    bus.start()?;

    let call = |path: &str, interface: &str, member: &str| {
        bus.call_method(Some(TEST), path, Some(interface), member, &())
    };
    let introspect = |path: &str| -> BusResult<String> {
        Ok(call(path, "org.freedesktop.DBus.Introspectable", "Introspect")?.read()?)
    };
    let property = |path: &str, interface: &str, member: &str| -> BusResult<String> {
        let m = bus.get_property(Some(TEST), path, Some(interface), member)?;
        Ok(m.read::<Variant<String>>()?.0)
    };
    let signal = |member: &str| -> BusResult<Message> {
        loop {
            match bus.process()? {
                Processed::Message(m) => {
                    assert!(m.is_signal(None, Some(member)), "{m:?}");
                    return Ok(m);
                }
                p => assert!(matches!(p, Processed::Progress)),
            }
        }
    };
    let mut out = String::new();

    call("/foo", TEST, "NoOperation")?;

    let r = bus.call_method(
        Some(TEST),
        "/foo",
        Some(TEST),
        "AlterSomething",
        &("hallo",),
    )?;
    assert_eq!(r.read::<&str>()?, "<<<hallo>>>");

    // One more call than here in the original, which tests that NULL and "" are the same.
    for _ in 0..2 {
        let e = call("/foo", TEST, "Doesntexist").unwrap_err();
        assert!(e.has_name(names::SD_BUS_ERROR_UNKNOWN_METHOD));
        assert_eq!(
            e.message,
            "Unknown method Doesntexist or interface org.freedesktop.systemd.test."
        );
    }

    let e = bus
        .call_method(
            Some(TEST),
            "/foo",
            Some(TEST),
            "AlterSomething",
            &(["hallo"],),
        )
        .unwrap_err();
    assert!(e.has_name(names::SD_BUS_ERROR_INVALID_ARGS));
    assert_eq!(
        e.message,
        "Invalid arguments 'as' to call org.freedesktop.systemd.test.AlterSomething(), expecting 's'."
    );

    assert_eq!(property("/foo", TEST, "Something")?, "<<<hallo>>>");
    bus.set_property(Some(TEST), "/foo", Some(TEST), "Something", &"test")?;
    assert_eq!(property("/foo", TEST, "Something")?, "test");
    bus.set_property(
        Some(TEST),
        "/foo",
        Some(TEST),
        "AutomaticIntegerProperty",
        &815u32,
    )?;
    bus.set_property(
        Some(TEST),
        "/foo",
        Some(TEST),
        "AutomaticStringProperty",
        &"Du Dödel, Du!",
    )?;

    out += &introspect("/foo")?;
    out += &introspect("/foo")?;
    assert_eq!(
        property("/value/xuzz", VALUE_TEST, "Value")?,
        "object 0x1e, path /value/xuzz"
    );
    for path in ["/", "/value", "/value/a", "/value/b"] {
        out += &introspect(path)?;
    }

    let get_all = |path: &str, interface: &str| {
        let i = Some("org.freedesktop.DBus.Properties");
        bus.call_method(Some(TEST), path, i, "GetAll", &(interface,))
    };
    out += &dump(&get_all("/foo", "")?);
    let e = get_all("/value/a", "org.freedesktop.systemd.ValueTest2").unwrap_err();
    assert!(e.has_name(names::SD_BUS_ERROR_UNKNOWN_INTERFACE));

    let manager = "org.freedesktop.DBus.ObjectManager";
    let e = call("/foo", manager, "GetManagedObjects").unwrap_err();
    assert!(e.has_name(names::SD_BUS_ERROR_UNKNOWN_METHOD));
    out += &dump(&call("/value", manager, "GetManagedObjects")?);

    for (path, interface, member, expected) in [
        ("/value/a", VALUE_TEST, "NotifyTest", "PropertiesChanged"),
        ("/value/a", VALUE_TEST, "NotifyTest2", "PropertiesChanged"),
        ("/foo", TEST, "EmitInterfacesAdded", "InterfacesAdded"),
        ("/foo", TEST, "EmitInterfacesRemoved", "InterfacesRemoved"),
        ("/foo", TEST, "EmitObjectAdded", "InterfacesAdded"),
        (
            "/foo",
            TEST,
            "EmitObjectWithManagerAdded",
            "InterfacesAdded",
        ),
        ("/foo", TEST, "EmitObjectRemoved", "InterfacesRemoved"),
    ] {
        call(path, interface, member)?;
        out += &dump(&signal(expected)?);
    }

    // What the original does not look at.
    let e = property("/foo", TEST, "Nope").unwrap_err();
    assert!(e.has_name(names::SD_BUS_ERROR_UNKNOWN_PROPERTY));
    assert_eq!(
        e.message,
        "Unknown interface org.freedesktop.systemd.test or property Nope."
    );
    let e = call("/nope", TEST, "Exit").unwrap_err();
    assert_eq!(
        e,
        Error::new(
            names::SD_BUS_ERROR_UNKNOWN_OBJECT,
            "Unknown object '/nope'."
        )
    );
    let e = bus
        .set_property(Some(TEST), "/value/a", Some(VALUE_TEST), "Value", &"x")
        .unwrap_err();
    assert!(e.has_name(names::SD_BUS_ERROR_PROPERTY_READ_ONLY));
    let e = bus
        .set_property(Some(TEST), "/foo", Some(TEST), "Something", &1u32)
        .unwrap_err();
    assert_eq!(
        e.message,
        "Incorrect parameters for property 'Something', expected 's', got 'u'."
    );
    let peer = "org.freedesktop.DBus.Peer";
    call("/foo", peer, "Ping")?;
    assert!(
        call("/foo", peer, "Pong")
            .unwrap_err()
            .has_name(names::SD_BUS_ERROR_UNKNOWN_METHOD)
    );

    call("/foo", TEST, "Exit")?;
    Ok(out)
}

#[test]
fn same_as_c() {
    let (a, b) = UnixStream::pair().unwrap();
    let s = std::thread::spawn(move || {
        server(a.into()).map(|s| (s.automatic_integer_property, s.automatic_string_property))
    });
    let ours = client(b.into()).unwrap();
    assert_eq!(s.join().unwrap().unwrap(), (815, "Du Dödel, Du!".into()));

    let expected = include_str!("../testdata/objects.txt");
    for (i, (ours, expected)) in ours.lines().zip(expected.lines()).enumerate() {
        assert_eq!(ours, expected, "line {}", i + 1);
    }
    assert_eq!(ours.lines().count(), expected.lines().count());
}

#[test]
fn registration() {
    static BAD_NAME: Vtable<(), ()> = Vtable::new(
        0,
        &[
            Vtable::nop_method("Foo", 0),
            Vtable::nop_method("has space", 0),
        ],
    );
    static GOOD: Vtable<(), ()> = Vtable::new(0, &[Vtable::nop_method("Foo", 0)]);
    static SAME_MEMBER: Vtable<(), ()> = Vtable::new(0, &[Vtable::nop_method("Foo", 0)]);
    static OTHER: Vtable<(), ()> = Vtable::new(0, &[Vtable::nop_method("Bar", 0)]);

    let o = ObjectServer::<(), ()>::new();
    let add = |t| o.add_object_vtable("/x", "org.test.iface", t, ());
    assert_eq!(add(&BAD_NAME).err(), Some(Errno::EINVAL));
    let slot = add(&GOOD).unwrap();
    assert_eq!(add(&GOOD).err(), Some(Errno::EEXIST));
    assert_eq!(add(&SAME_MEMBER).err(), Some(Errno::EEXIST));
    let other = add(&OTHER).unwrap();
    assert_eq!(
        o.add_fallback_vtable("/x", "org.test.iface2", &GOOD, |_, _| Ok(Some(())))
            .err(),
        Some(Errno::EPROTOTYPE)
    );
    o.remove(slot);
    o.remove(other);
    o.add_fallback_vtable("/x", "org.test.iface2", &GOOD, |_, _| Ok(Some(())))
        .unwrap();
    assert_eq!(
        o.add_object_vtable("/x", "org.freedesktop.DBus.Peer", &GOOD, ())
            .err(),
        Some(Errno::EINVAL)
    );
}

/// Text that cannot be sent costs the caller an answer at worst, but nobody the connection.
#[test]
fn unsendable_text() {
    const BAD: &str = "/mnt/a\u{fffe}b";
    static VTABLE: Vtable<(), ()> = Vtable::new(
        0,
        &[
            Vtable::method(
                "Reply",
                &[],
                &[("s", "")],
                |_, _, m| Ok(m.reply_method_return(&(BAD,))?),
                0,
            ),
            Vtable::method("Fail", &[], &[], |_, _, _| Err(Error::new("a.b.C", BAD)), 0),
            Vtable::method(
                "FailUnescaped",
                &[],
                &[],
                |_, _, _| Err(Error::from_errno(Errno::EIO, BAD)),
                0,
            ),
            Vtable::nop_method("Fine", 0),
            Vtable::property(
                "Where",
                "s",
                |_, _, r| Ok(r.append(BAD)?),
                SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE,
            ),
        ],
    );

    let (a, b) = UnixStream::pair().unwrap();
    let server = std::thread::spawn(move || -> BusResult {
        let bus = Bus::new();
        bus.set_fd(a.into())?;
        bus.set_server(Id128::make("0123456789abcdef0123456789abcdef"))?;
        bus.start()?;
        let o = ObjectServer::<(), ()>::new();
        o.add_object_vtable("/foo", "a.b", &VTABLE, ())?;
        loop {
            match bus.process() {
                Ok(Processed::Message(m)) if m.type_() == MessageType::MethodCall => {
                    assert!(o.dispatch(&mut (), &bus, &m)?);
                    let r = o.emit_properties_changed(&mut (), &bus, "/foo", "a.b", None);
                    assert_eq!(r.unwrap_err().errno(), Errno::EINVAL);
                }
                Ok(Processed::Idle) => {
                    bus.wait(u64::MAX)?;
                }
                Ok(_) => (),
                Err(Errno::ECONNRESET) => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
    });

    let bus = Bus::new();
    bus.set_fd(b.into()).unwrap();
    bus.start().unwrap();
    let call = |interface: &str, member: &str, usec| {
        let mut m = bus
            .new_method_call(None, "/foo", Some(interface), member)
            .unwrap();
        match member {
            "Get" => m.append_args(&("a.b", "Where")).unwrap(),
            "GetAll" => m.append_args(&("a.b",)).unwrap(),
            _ => (),
        }
        bus.call(m, usec)
            .map(drop)
            .map_err(|e| (e.name.clone(), e.message.clone()))
    };
    let invalid = || {
        Err((
            "org.freedesktop.DBus.Error.InvalidArgs".into(),
            "Invalid argument".into(),
        ))
    };
    assert_eq!(call("a.b", "Reply", 0), invalid());
    assert_eq!(
        call("a.b", "Fail", 0),
        Err(("a.b.C".into(), "/mnt/a\u{fffd}\u{fffd}\u{fffd}b".into()))
    );
    assert_eq!(call("org.freedesktop.DBus.Properties", "Get", 0), invalid());
    assert_eq!(
        call("org.freedesktop.DBus.Properties", "GetAll", 0),
        invalid()
    );
    let (name, _) = call("a.b", "FailUnescaped", 300_000).unwrap_err();
    assert_eq!(name, names::SD_BUS_ERROR_TIMEOUT);
    assert_eq!(call("a.b", "Fine", 0), Ok(()));

    bus.flush_close();
    server.join().unwrap().unwrap();
}
