use std::collections::BTreeMap;

use sd_basic::runtime_scope::RuntimeScope;
use sd_bus::names::BUS_ERROR_NOT_SUBSCRIBED;
use sd_bus::{ObjectPath, Processed, Value, Variant};

use super::*;
use crate::dbus_unit::bus_unit_track_add_name;
use crate::manager::{
    ManagerObjective, ManagerTestRunFlags, manager_free, manager_loop, manager_new,
};

/// The expected data is what upstream prints for `--bus-introspect=`.
#[test]
fn introspection_data() {
    for (interface, expected) in [
        (
            "org.freedesktop.systemd1.Manager",
            include_str!("bus-introspect/Manager.xml"),
        ),
        (
            "org.freedesktop.systemd1.Job",
            include_str!("bus-introspect/Job.xml"),
        ),
        (
            "org.freedesktop.systemd1.Unit",
            include_str!("bus-introspect/Unit.xml"),
        ),
        (
            "org.freedesktop.LogControl1",
            include_str!("bus-introspect/LogControl1.xml"),
        ),
    ] {
        let mut out = String::new();
        bus_manager_introspect_implementations(&mut out, interface).unwrap();
        for (ours, theirs) in out.lines().zip(expected.lines()) {
            assert_eq!(ours, theirs, "{interface}");
        }
        assert_eq!(out.len(), expected.len(), "{interface}");
    }
}

#[test]
fn introspection_patterns() {
    let mut out = String::new();
    bus_manager_introspect_implementations(&mut out, "list").unwrap();
    assert!(out.starts_with("/org/freedesktop/systemd1\torg.freedesktop.systemd1.Manager\n"));
    assert_eq!(out.lines().count(), 15);
    assert_eq!(
        bus_manager_introspect_implementations(&mut out, "/foo"),
        Err(Errno::ENOENT)
    );
}

/// All vtables are accepted, on the paths where upstream has them.
#[test]
fn objects_can_be_registered() {
    let server = ObjectServer::new();
    for i in &BUS_OBJECTS {
        bus_add_implementation(&server, i).unwrap();
    }
}

#[test]
fn property_names() {
    let mut out = String::new();
    dump_bus_properties(&mut out);
    assert_eq!(out, include_str!("bus-introspect/properties.txt"));
}

/// Everything for a comparison with upstream.
#[test]
#[ignore = "needs a directory in $DUMP_BUS_INTERFACES"]
fn dump() {
    let dir = std::env::var("DUMP_BUS_INTERFACES").unwrap();
    for i in BUS_OBJECTS
        .iter()
        .flat_map(|i| std::iter::once(i).chain(i.children))
    {
        let mut out = String::new();
        bus_manager_introspect_implementations(&mut out, i.interface).unwrap();
        std::fs::write(format!("{dir}/{}", i.interface), out).unwrap();
    }
    let mut out = String::new();
    dump_bus_properties(&mut out);
    std::fs::write(format!("{dir}/properties"), out).unwrap();
}

/// A manager that serves its private socket while `client` runs. The only unit file is that of
/// foo.target. Transient units can be created, but starting anything with a cgroup fails.
fn with_client(client: impl FnOnce(Bus) + Send + 'static) {
    with_client_and_manager(|_| (), client, |_| ());
}

fn temporary_directory() -> std::path::PathBuf {
    static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("test-core-dbus-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A name for the directory that is short enough for sockets in it, as long as the file is open.
fn short_path(dir: &std::path::Path) -> (std::fs::File, String) {
    let f = std::fs::File::open(dir).unwrap();
    let path = format!("/proc/{}/fd/{}", std::process::id(), f.as_raw_fd());
    (f, path)
}

/// `setup` comes before anything is connected, `check` after `client` has disconnected.
fn with_client_and_manager(
    setup: impl FnOnce(&mut Manager),
    client: impl FnOnce(Bus) + Send + 'static,
    check: impl FnOnce(&mut Manager),
) {
    let dir = temporary_directory();
    let path = |s: &str| dir.join(s).to_str().unwrap().to_owned();
    std::fs::create_dir_all(path("systemd")).unwrap();
    std::fs::create_dir_all(path("units")).unwrap();
    std::fs::write(path("units/foo.target"), "[Unit]\nDescription=Foo\n").unwrap();

    let mut m = manager_new(
        RuntimeScope::User,
        ManagerTestRunFlags::MINIMAL | ManagerTestRunFlags::DONT_OPEN_EXECUTOR,
    )
    .unwrap();
    let (_dir, runtime) = short_path(&dir);
    m.prefix[ExecDirectoryType::Runtime as usize] = Some(runtime.clone());
    m.lookup_paths.search_path = vec![path("control"), path("transient"), path("units")];
    m.lookup_paths.transient = Some(path("transient"));
    m.lookup_paths.runtime_control = Some(path("control"));
    bus_init_private(&mut m).unwrap();
    setup(&mut m);

    let address = format!("unix:path={runtime}/systemd/private");
    let thread = std::thread::spawn(move || {
        let connect = || {
            let bus = Bus::new();
            bus.set_address(address.clone()).unwrap();
            bus.start().unwrap();
            bus
        };
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| client(connect())));
        call(&connect(), "Exit", &()).unwrap();
        r
    });
    m.started = true;
    manager_loop(&mut m).unwrap();
    assert_eq!(m.objective, ManagerObjective::Exit);
    let r = thread.join().unwrap();

    // The ends of the connections are noticed, on a busy computer later.
    for n in 0..10_000 {
        if n >= 20 && m.bus.private_buses.is_empty() {
            break;
        }
        sd_event::run(&mut *m, 1000).unwrap();
    }
    assert!(m.bus.private_buses.is_empty());
    if let Err(e) = r {
        std::panic::resume_unwind(e);
    }
    check(&mut m);

    bus_done(&mut m);
    assert!(m.bus.connections.is_empty());
    manager_free(m);
    let _ = std::fs::remove_dir_all(dir);
}

const MANAGER: (&str, &str) = (
    "/org/freedesktop/systemd1",
    "org.freedesktop.systemd1.Manager",
);

fn call<T: sd_bus::EncodeArgs>(bus: &Bus, member: &str, args: &T) -> BusResult<Message> {
    bus.call_method(None, MANAGER.0, Some(MANAGER.1), member, args)
}

#[test]
fn private_connection() {
    with_client(|bus| {
        let reply = call(&bus, "ListUnits", &()).unwrap();
        assert_eq!(reply.signature(true), "a(ssssssouso)");

        let e = call(&bus, "GetUnit", &("foo.service",)).unwrap_err();
        assert_eq!(
            e,
            Error::new(
                "org.freedesktop.systemd1.NoSuchUnit",
                "Unit foo.service not loaded."
            )
        );
        let e = call(&bus, "GetUnit", &(1u32,)).unwrap_err();
        assert_eq!(
            e.message,
            "Invalid arguments 'u' to call org.freedesktop.systemd1.Manager.GetUnit(), expecting 's'."
        );
        let e = call(&bus, "Reboot", &()).unwrap_err();
        assert_eq!(e.message, "Reboot is only supported by system manager.");
        let e = bus
            .call_method(None, "/org/freedesktop/systemd1/job/7", None, "Cancel", &())
            .unwrap_err();
        assert_eq!(e.name, "org.freedesktop.DBus.Error.UnknownObject");

        // Private connections do not have to subscribe, but may.
        call(&bus, "Subscribe", &()).unwrap();

        call(&bus, "SetEnvironment", &(vec!["FOO=bar"],)).unwrap();
        let env = bus
            .get_property(None, MANAGER.0, Some(MANAGER.1), "Environment")
            .unwrap();
        let Variant(env): Variant<Vec<&str>> = env.read().unwrap();
        assert!(env.contains(&"FOO=bar"));

        let malloc = bus
            .call_method(
                Some("org.freedesktop.systemd1"),
                "/org/freedesktop/MemoryAllocation1",
                Some("org.freedesktop.MemoryAllocation1"),
                "GetMallocInfo",
                &(),
            )
            .unwrap();
        assert_eq!(malloc.signature(true), "h");
    });
}

/// Every getter appends what its vtable promises.
#[test]
fn all_properties() {
    with_client(|bus| {
        let get_all = |path: &str| {
            bus.call_method(
                None,
                path,
                Some("org.freedesktop.DBus.Properties"),
                "GetAll",
                &("",),
            )
            .unwrap()
        };
        let reply = get_all(MANAGER.0);
        let properties: BTreeMap<&str, Value> = reply.read().unwrap();
        assert_eq!(properties["Version"], "262.2".into());
        assert!(properties.len() > 100);

        for unit in [
            "foo.service",
            "foo.target",
            "foo.socket",
            "foo.slice",
            "foo.timer",
            "foo.path",
            "foo-bar.mount",
        ] {
            let reply = call(&bus, "LoadUnit", &(unit,)).unwrap();
            let path: ObjectPath<'_> = reply.read().unwrap();
            let reply = get_all(&path);
            let properties: BTreeMap<&str, Value> = reply.read().unwrap();
            assert_eq!(properties["Id"], unit.into());
            assert_eq!(properties["ActiveState"], "inactive".into());
        }
    });
}

fn next_signal(bus: &Bus) -> Message {
    loop {
        match bus.process().unwrap() {
            // Not what the bus itself has to say.
            Processed::Message(m)
                if m.is_signal(None, None) && m.sender() != Some("org.freedesktop.DBus") =>
            {
                return m;
            }
            Processed::Idle => assert!(bus.wait(5_000_000).unwrap(), "no signal in time"),
            _ => (),
        }
    }
}

/// The signals up to JobRemoved, as `member object-or-unit detail`.
fn signals_of_job(bus: &Bus) -> Vec<String> {
    let mut l = Vec::new();
    loop {
        let s = next_signal(bus);
        match s.member().unwrap() {
            member @ ("UnitNew" | "UnitRemoved") => {
                let (id, _): (&str, ObjectPath<'_>) = s.read_args().unwrap();
                l.push(format!("{member} {id}"));
            }
            "JobNew" => {
                let (_, _, unit): (u32, ObjectPath<'_>, &str) = s.read_args().unwrap();
                l.push(format!("JobNew {unit}"));
            }
            "PropertiesChanged" => {
                let (interface, changed, _): (&str, BTreeMap<&str, Value>, Vec<&str>) =
                    s.read_args().unwrap();
                let state = changed
                    .get("ActiveState")
                    .or(changed.get("State"))
                    .and_then(|v| v.as_str());
                l.push(format!(
                    "{} {}",
                    interface.rsplit('.').next().unwrap(),
                    state.unwrap_or("-")
                ));
            }
            "JobRemoved" => {
                let (_, _, unit, result): (u32, ObjectPath<'_>, &str, &str) =
                    s.read_args().unwrap();
                l.push(format!("JobRemoved {unit} {result}"));
                return l;
            }
            other => panic!("{other}"),
        }
    }
}

#[test]
fn starting_a_unit() {
    with_client(|bus| {
        let reply = call(&bus, "StartUnit", &("foo.target", "replace")).unwrap();
        assert!(
            reply
                .read::<ObjectPath<'_>>()
                .unwrap()
                .starts_with("/org/freedesktop/systemd1/job/")
        );
        assert_eq!(
            signals_of_job(&bus),
            [
                "UnitNew foo.target",
                "JobNew foo.target",
                "UnitNew shutdown.target",
                "Unit inactive",
                "Unit active",
                "JobRemoved foo.target done"
            ]
        );
    });
}

#[test]
fn transient_units() {
    with_client(|bus| {
        let start = |name: &str, mode: &str, properties: Vec<(&str, Value)>| {
            let aux: Vec<(&str, Vec<(&str, Value)>)> = Vec::new();
            call(&bus, "StartTransientUnit", &(name, mode, properties, aux))
        };
        let description = || ("Description", Value::from("Something"));

        let e = start("bar.slice", "sideways", vec![]).unwrap_err();
        assert_eq!(e.message, "Job mode sideways is invalid.");
        let e = start(
            "bar.slice",
            "fail",
            vec![description(), ("Foo", true.into())],
        )
        .unwrap_err();
        assert_eq!(e.name, "org.freedesktop.DBus.Error.PropertyReadOnly");
        assert_eq!(e.message, "Cannot set property Foo, or unknown property.");
        let e = start("bar.slice", "fail", vec![("Description", true.into())]).unwrap_err();
        assert_eq!(
            e.message,
            "Failed to set unit properties: Unexpected message contents"
        );
        let e = start("foo.target", "fail", vec![]).unwrap_err();
        assert_eq!(
            e.message,
            "Unit type target does not support transient units."
        );
    });
}

#[test]
fn setting_properties() {
    with_client(|bus| {
        let set = |properties: Vec<(&str, Value)>| {
            call(&bus, "SetUnitProperties", &("foo.target", true, properties)).map(drop)
        };
        let get = |name: &str| {
            let path = "/org/freedesktop/systemd1/unit/foo_2etarget";
            let reply = bus
                .get_property(None, path, Some("org.freedesktop.systemd1.Unit"), name)
                .unwrap();
            reply.read::<Value>().unwrap()
        };
        let strings =
            |l: &[&str]| Value::Array("s".into(), l.iter().map(|s| Value::from(*s)).collect());

        // Else the unit is forgotten in between.
        call(&bus, "StartUnit", &("foo.target", "replace")).unwrap();

        // All or nothing.
        let e = set(vec![
            ("Description", "New".into()),
            ("Markers", strings(&["foo"])),
        ])
        .unwrap_err();
        assert_eq!(
            e,
            Error::new(
                "org.freedesktop.systemd1.BadUnitSetting",
                "Unknown marker \"foo\"."
            )
        );
        assert_eq!(get("Description"), "Foo".into());

        set(vec![
            ("Description", "New %n".into()),
            ("Markers", strings(&["needs-restart"])),
        ])
        .unwrap();
        assert_eq!(get("Description"), "New %n".into());
        assert_eq!(get("Markers"), strings(&["needs-restart"]));
        set(vec![("Markers", strings(&["-needs-restart"]))]).unwrap();
        assert_eq!(get("Markers"), strings(&[]));

        let Value::Array(_, paths) = get("DropInPaths") else {
            panic!()
        };
        let path = paths[0].as_str().unwrap();
        assert!(path.ends_with("/control/foo.target.d/50-Description.conf"));
        assert!(
            std::fs::read_to_string(path)
                .unwrap()
                .ends_with("\n[Unit]\nDescription=New %%n\n")
        );
    });
}

/// A bus of its own, so that nobody takes away the name of the real manager.
struct Daemon {
    process: std::process::Child,
    address: String,
    dir: std::path::PathBuf,
    _dir: std::fs::File,
}

impl Daemon {
    fn start() -> Self {
        let dir = temporary_directory();
        // A service that is activated through us.
        std::fs::write(
            dir.join("test.Activated.service"),
            "[D-BUS Service]\nName=test.Activated\nExec=/bin/false\nSystemdService=missing.service\n",
        )
        .unwrap();
        let (_dir, short) = short_path(&dir);
        let config = dir.join("bus.conf");
        std::fs::write(
            &config,
            format!(
                "<busconfig><type>session</type><listen>unix:dir={short}</listen><servicedir>{0}</servicedir>\
                 <policy context='default'><allow send_destination='*' eavesdrop='true'/><allow eavesdrop='true'/>\
                 <allow own='*'/></policy></busconfig>",
                dir.display()
            ),
        )
        .unwrap();
        let mut process = std::process::Command::new("dbus-daemon")
            .arg(format!("--config-file={}", config.display()))
            .args([
                "--systemd-activation",
                "--nofork",
                "--nopidfile",
                "--print-address",
            ])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut address = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(process.stdout.take().unwrap()),
            &mut address,
        )
        .unwrap();
        let address = address.trim().to_owned();
        // SAFETY: nobody else reads the environment, the test runs alone.
        unsafe { std::env::set_var("DBUS_SESSION_BUS_ADDRESS", &address) };
        Self {
            process,
            address,
            dir,
            _dir,
        }
    }

    fn signal(&self, signal: i32) {
        // SAFETY: no pointers involved, and the child was not reaped yet.
        assert_eq!(unsafe { libc::kill(self.process.id() as i32, signal) }, 0);
    }

    fn kill(&mut self) {
        self.process.kill().unwrap();
        self.process.wait().unwrap();
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

const SYSTEMD: &str = "org.freedesktop.systemd1";

fn wait_for_name(bus: &Bus, name: &str) {
    while bus.get_name_owner(name).is_err() {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn call_bus<T: sd_bus::EncodeArgs>(bus: &Bus, member: &str, args: &T) -> BusResult<Message> {
    bus.call_method(Some(SYSTEMD), MANAGER.0, Some(MANAGER.1), member, args)
}

const POLKIT: &str = "org.freedesktop.PolicyKit1";

static POLKIT_TEST_VTABLE: BusVtable = BusVtable::new(
    0,
    &[BusVtable::method(
        "Ask",
        &[("s", "action")],
        &[("b", "admin")],
        |m, _, message| {
            let flags = sd_bus::bus_polkit::PolkitFlags::ALWAYS_QUERY;
            let details = [("unit", "foo.service")];
            // Two questions, the second one after the answer to the first.
            let mut answer = false;
            for action in ["always", message.read()?] {
                let r = crate::bus_polkit::bus_verify_polkit_async_full(
                    m, message, action, &details, None, flags,
                )?;
                let Some(admin) = r else { return Ok(()) };
                answer = admin;
            }
            Ok(message.reply_method_return(&(answer,))?)
        },
        sd_bus::bus_objects::SD_BUS_VTABLE_UNPRIVILEGED,
    )],
);

/// Answers like polkit. Returns when asked for "quit".
fn fake_polkit(address: &str) {
    let bus = Bus::open_address(address).unwrap();
    bus.request_name(POLKIT, 0).unwrap();
    loop {
        let m = match bus.process().unwrap() {
            Processed::Message(m)
                if m.is_method_call(Some("org.freedesktop.PolicyKit1.Authority"), None) =>
            {
                m
            }
            Processed::Idle => {
                bus.wait(u64::MAX).unwrap();
                continue;
            }
            _ => continue,
        };
        assert_eq!(m.signature(true), "(sa{sv})sa{ss}us");
        type Args<'a> = (
            (&'a str, BTreeMap<&'a str, Value>),
            &'a str,
            BTreeMap<&'a str, &'a str>,
            u32,
            &'a str,
        );
        let (_, action, details, flags, _): Args<'_> = m.read_args().unwrap();
        assert_eq!(details, BTreeMap::from([("unit", "foo.service")]));
        // Not interactive, since the call did not say so.
        assert_eq!(flags, 2);

        let result = |authorized: bool, challenge: bool, result: &str| {
            m.reply_method_return(&((
                authorized,
                challenge,
                BTreeMap::from([("polkit.result", result)]),
            ),))
                .unwrap();
        };
        match action {
            "always" => result(true, false, "yes"),
            "admin" => result(true, false, "auth_admin"),
            "challenge" => result(false, true, ""),
            "quit" => {
                result(false, false, "no");
                return bus.flush().unwrap();
            }
            _ => m.reply_method_error(&Error::new("foo.Bar", "Oh")).unwrap(),
        }
    }
}

#[test]
#[ignore = "needs dbus-daemon, and changes the environment of the process"]
fn api_bus() {
    sd_basic::log::log_parse_environment_variables();
    let mut daemon = Daemon::start();
    let address = daemon.address.clone();

    with_client_and_manager(
        |m| {
            bus_init_api(m).unwrap();
            assert!(!m.bus.api_bus_ready);
            m.bus
                .objects
                .add_object_vtable(
                    "/test",
                    "test.Polkit",
                    &POLKIT_TEST_VTABLE,
                    BusObject::Manager,
                )
                .unwrap();
        },
        move |private| {
            let bus = Bus::open_address(&address).unwrap();
            wait_for_name(&bus, SYSTEMD);
            let name = bus.get_unique_name().unwrap();

            call_bus(&bus, "Subscribe", &()).unwrap();
            let e = call_bus(&bus, "Subscribe", &()).unwrap_err();
            assert_eq!(
                e,
                Error::new(
                    "org.freedesktop.systemd1.AlreadySubscribed",
                    "Client is already subscribed."
                )
            );
            call(&private, "SetEnvironment", &(vec!["A=b"],)).unwrap();

            let refs = || {
                let path = "/org/freedesktop/systemd1/unit/foo_2etarget";
                let interface = Some("org.freedesktop.systemd1.Unit");
                let reply = bus
                    .get_property(Some(SYSTEMD), path, interface, "Refs")
                    .unwrap();
                let Variant(refs): Variant<Vec<String>> = reply.read().unwrap();
                refs
            };
            // Dropping a reference does not load a unit.
            let e = call_bus(&bus, "UnrefUnit", &("foo.target",)).unwrap_err();
            assert_eq!(e.name, "org.freedesktop.systemd1.NoSuchUnit");
            let other = Bus::open_address(&address).unwrap();
            call_bus(&other, "RefUnit", &("foo.target",)).unwrap();
            // That of somebody else stays.
            call_bus(&bus, "UnrefUnit", &("foo.target",)).unwrap();
            assert_eq!(refs(), [other.get_unique_name().unwrap()]);
            call_bus(&bus, "RefUnit", &("foo.target",)).unwrap();
            call_bus(&other, "UnrefUnit", &("foo.target",)).unwrap();
            call_bus(&bus, "RefUnit", &("foo.target",)).unwrap();
            assert_eq!(refs(), [name.clone(), name.clone()]);
            call_bus(&bus, "UnrefUnit", &("foo.target",)).unwrap();
            assert_eq!(refs(), [name]);

            let e = bus
                .call_method(
                    Some("org.freedesktop.DBus"),
                    "/org/freedesktop/DBus",
                    Some("org.freedesktop.DBus"),
                    "StartServiceByName",
                    &("test.Activated", 0u32),
                )
                .unwrap_err();
            // There is no dbus.service here, which looks as if it had been stopped.
            assert_eq!(
                e,
                Error::new(
                    BUS_ERROR_SHUTTING_DOWN,
                    "Refusing activation, D-Bus is shutting down."
                )
            );

            // "self" is found by the process that asks.
            let path = "/org/freedesktop/systemd1/unit/self";
            let e = bus
                .get_property(
                    Some(SYSTEMD),
                    path,
                    Some("org.freedesktop.systemd1.Unit"),
                    "Id",
                )
                .unwrap_err();
            assert_eq!(e.message, format!("Unknown object '{path}'."));

            // Without polkit the answer is no.
            let ask = |action: &str| -> BusResult<bool> {
                let reply = bus.call_method(
                    Some(SYSTEMD),
                    "/test",
                    Some("test.Polkit"),
                    "Ask",
                    &(action,),
                )?;
                Ok(reply.read::<bool>()?)
            };
            assert_eq!(ask("admin"), Err(Errno::EACCES.into()));
            let polkit = std::thread::spawn({
                let address = address.clone();
                move || fake_polkit(&address)
            });
            wait_for_name(&bus, POLKIT);
            assert_eq!(ask("admin"), Ok(true));
            assert_eq!(ask("always"), Ok(false));
            let e = ask("challenge").unwrap_err();
            assert_eq!(
                e.name,
                "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired"
            );
            assert_eq!(ask("error"), Err(Error::new("foo.Bar", "Oh")));
            assert_eq!(ask("quit"), Err(Errno::EACCES.into()));
            polkit.join().unwrap();

            // Without subscription the client still hears of its own job. As there is no dbus.service here
            // the manager then disconnects.
            call_bus(&bus, "Unsubscribe", &()).unwrap();
            assert_eq!(
                call_bus(&bus, "Unsubscribe", &()).unwrap_err().name,
                BUS_ERROR_NOT_SUBSCRIBED
            );
            bus.add_match("type='signal',sender='org.freedesktop.systemd1'")
                .unwrap();
            call_bus(&bus, "StartUnit", &("foo.target", "replace")).unwrap();
            assert_eq!(next_signal(&bus).member(), Some("PropertiesChanged"));
            while next_signal(&bus).member() != Some("JobNew") {}
        },
        |m| {
            let connect = |m: &mut Manager| {
                bus_init_api(m).unwrap();
                while !m.bus.api_bus_ready {
                    sd_event::run(m, 1_000_000).unwrap();
                }
            };
            let subscribers = |m: &Manager| m.bus.subscribed.as_ref().map(BusTrack::to_strv);
            assert!(m.bus.polkit_registry.is_empty());
            let u = m.unit("foo.target").unwrap();
            assert!(m.bus.api_bus.is_none() && m[u].bus_track.is_none());

            // Subscribers survive a new connection, if it is to the same bus.
            connect(m);
            let client = Bus::open_address(&daemon.address).unwrap();
            let name = client.get_unique_name().unwrap();
            let bus = m.bus.api_bus.clone().unwrap();
            bus_track_new(m, &bus, BusTrackOwner::Subscribed, false).unwrap();
            assert_eq!(
                bus_track_add_name(m, BusTrackOwner::Subscribed, ":1.999"),
                Err(Errno::ENXIO)
            );
            assert_eq!(
                bus_track_add_name(m, BusTrackOwner::Subscribed, &name),
                Ok(true)
            );
            let id = m.bus.bus_id;
            bus_done_api(m);
            assert_eq!(m.bus.subscribed_as_strv, std::slice::from_ref(&name));
            assert_eq!((m.bus.bus_id, m.bus.deserialized_bus_id), (Id128::NULL, id));
            connect(m);
            assert_eq!(subscribers(m), Some(vec![name.clone()]));

            // Unless they are gone.
            drop(client);
            while subscribers(m) != Some(vec![]) {
                sd_event::run(m, 1_000_000).unwrap();
            }

            // What was tracked before a reexecution is not waited for while the bus daemon does not answer.
            let client = Bus::open_address(&daemon.address).unwrap();
            let name = client.get_unique_name().unwrap();
            bus_done_api(m);
            daemon.signal(libc::SIGSTOP);
            bus_init_api(m).unwrap();
            let start = std::time::Instant::now();
            for name in [&name, ":1.999", &name] {
                bus_unit_track_add_name(m, u, name).unwrap();
            }
            assert!(start.elapsed() < std::time::Duration::from_secs(5));
            let refs = |m: &Manager| m[u].bus_track.as_ref().map(BusTrack::to_strv);
            assert_eq!(refs(m).unwrap().len(), 3);
            daemon.signal(libc::SIGCONT);
            while refs(m) != Some(vec![name.clone(), name.clone()]) {
                sd_event::run(m, 1_000_000).unwrap();
            }
            drop(client);
            while refs(m).is_some() {
                sd_event::run(m, 1_000_000).unwrap();
            }

            daemon.kill();
            while m.bus.api_bus.is_some() {
                sd_event::run(m, 1_000_000).unwrap();
            }
            assert!(
                !m.bus.api_bus_ready && m.bus.subscribed.is_none() && m.bus.connections.is_empty()
            );

            daemon = Daemon::start();
            m.bus.subscribed_as_strv = vec![name];
            m.bus.deserialized_bus_id = id;
            connect(m);
            assert!(
                m.bus.subscribed.is_none()
                    && m.bus.subscribed_as_strv.is_empty()
                    && m.bus.bus_id != id
            );
        },
    );
}
