//! Against a dbus-daemon of our own, if there is one in $PATH. Nothing here touches the buses of the
//! machine the test runs on.

use sd_basic::Errno;
use sd_bus::bus_control::{name_creds_result, request_name_result};
use sd_bus::bus_creds::*;
use sd_bus::error::BusResult;
use sd_bus::*;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

const NAME: &str = "org.freedesktop.systemd.test";
const DRIVER: &str = "org.freedesktop.DBus";

struct Daemon {
    child: Child,
    dir: PathBuf,
}

impl Daemon {
    fn start(name: &str) -> Option<Self> {
        let dir = std::env::temp_dir().join(format!("sd-bus-{name}-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let conf = dir.join("bus.conf");
        std::fs::write(
            &conf,
            format!(
                r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <listen>unix:path={}/bus</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>"#,
                dir.display()
            ),
        )
        .unwrap();
        let child = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", conf.display()))
            .arg("--nofork")
            .stdin(Stdio::null())
            .spawn();
        let Ok(child) = child else {
            eprintln!("No dbus-daemon, skipping.");
            std::fs::remove_dir_all(dir).unwrap();
            return None;
        };
        Some(Self { child, dir })
    }

    fn connect(&self) -> Bus {
        let bus = Bus::new();
        bus.set_address(format!("unix:path={}/bus", self.dir.display()))
            .unwrap();
        bus.set_bus_client(true).unwrap();
        // The daemon may still be starting up.
        bus.set_watch_bind(true).unwrap();
        bus.set_description("test".into()).unwrap();
        bus.start().unwrap();
        bus
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The next message, NameAcquired and the like left out.
fn next(bus: &Bus) -> Message {
    loop {
        match bus.process().unwrap() {
            Processed::Message(m)
                if m.is_signal(Some(DRIVER), Some("NameAcquired"))
                    || m.is_signal(Some(DRIVER), Some("NameLost")) => {}
            Processed::Message(m) => return m,
            Processed::Progress => (),
            Processed::Idle => assert!(bus.wait(5_000_000).unwrap(), "nothing happens"),
        }
    }
}

#[test]
fn names() -> BusResult {
    let Some(daemon) = Daemon::start("names") else {
        return Ok(());
    };
    let (a, b) = (daemon.connect(), daemon.connect());

    assert_eq!(a.unique_name(), None);
    let name_a = a.get_unique_name()?;
    assert!(name_a.starts_with(':'));
    assert_eq!(a.can_send(b'h'), Ok(true));

    assert_eq!(a.request_name(NAME, 0), Ok(true));
    assert_eq!(
        a.request_name(NAME, 0).unwrap_err().errno(),
        Errno::EALREADY
    );
    assert_eq!(b.request_name(NAME, 0).unwrap_err().errno(), Errno::EEXIST);
    assert_eq!(b.release_name(NAME).unwrap_err().errno(), Errno::EADDRINUSE);
    assert_eq!(b.get_name_owner(NAME), Ok(name_a.clone()));
    assert!(a.list_names()?.contains(&NAME.to_owned()));
    assert!(a.list_activatable_names()?.contains(&DRIVER.to_owned()));
    assert_eq!(b.request_name(NAME, SD_BUS_NAME_QUEUE), Ok(false));

    // The name goes to who waited for it.
    b.add_match(
        "type='signal',sender='org.freedesktop.DBus',member='NameOwnerChanged',arg0='org.freedesktop.systemd.test'",
    )?;
    a.release_name(NAME)?;
    let m = next(&b);
    let name_b = b.get_unique_name()?;
    assert_eq!(
        m.read_args::<(&str, &str, &str)>(),
        Ok((NAME, name_a.as_str(), name_b.as_str()))
    );
    b.release_name(NAME)?;
    assert_eq!(b.release_name(NAME).unwrap_err().errno(), Errno::ESRCH);
    let e = b.get_name_owner(NAME).unwrap_err();
    assert!(e.has_name(names::SD_BUS_ERROR_NAME_HAS_NO_OWNER));

    let cookie = b.request_name_async(NAME, 0)?;
    let m = loop {
        let m = next(&b);
        if m.reply_cookie() == cookie {
            break m;
        }
    };
    assert_eq!(request_name_result(&m), Ok(true));

    for name in ["foo", ":1.7", "org.freedesktop.DBus"] {
        assert_eq!(a.request_name(name, 0).unwrap_err().errno(), Errno::EINVAL);
    }
    Ok(())
}

#[test]
fn calls_and_signals() -> BusResult {
    let Some(daemon) = Daemon::start("calls") else {
        return Ok(());
    };
    let (a, b) = (daemon.connect(), daemon.connect());
    a.request_name(NAME, 0)?;

    let rule = MatchRule::parse("type='signal',interface='foo.bar',arg0='yes'")?;
    let cookie = b.add_match_async(&rule.to_string())?.unwrap();
    assert_eq!(next(&b).reply_cookie(), cookie);
    assert_eq!(
        b.add_match_async("path='/org/freedesktop/DBus/Local'")?,
        None
    );
    assert!(b.add_match("foo").is_err());

    a.emit_signal("/a", "foo.bar", "Notify", &("no",))?;
    a.emit_signal("/a", "foo.bar", "Notify", &("yes",))?;
    a.emit_signal_to(
        b.unique_name().as_deref(),
        "/a",
        "foo.bar",
        "NotifyTo",
        &("no",),
    )?;
    let m = next(&b);
    assert!(rule.matches(&m) && m.is_signal(Some("foo.bar"), Some("Notify")));
    let m = next(&b);
    assert!(!rule.matches(&m) && m.is_signal(Some("foo.bar"), Some("NotifyTo")));
    b.remove_match(&rule.to_string())?;

    let cookie = b.call_method_async(Some(NAME), "/", Some("foo.bar"), "Foo", &(1u32,))?;
    let m = next(&a);
    assert!(m.is_method_call(Some("foo.bar"), Some("Foo")));
    assert_eq!(m.sender(), b.unique_name().as_deref());

    // Who is that? The answer has to wait for one of the bus.
    let creds = a.get_connection_credentials_async(m.sender().unwrap())?;
    let reply = next(&a);
    assert_eq!(reply.reply_cookie(), creds);
    let c = name_creds_result(&reply, m.sender(), SD_BUS_CREDS_EUID | SD_BUS_CREDS_PID)?;
    assert_eq!(c.euid(), Ok(nix::unistd::getuid().as_raw()));
    assert_eq!(c.pid(), Ok(std::process::id() as i32));
    assert_eq!(m.query_sender_privilege(Some(21)), Ok(true));

    m.reply_method_return(&(m.read::<u32>()? + 1,))?;
    let r = next(&b);
    assert_eq!((r.reply_cookie(), r.read::<u32>()), (cookie, Ok(2)));

    // Calling ourselves would never return.
    let m = a.new_method_call(Some(NAME), "/", Some("foo.bar"), "Foo")?;
    assert_eq!(a.call(m, 0).unwrap_err().errno(), Errno::ELOOP);

    let e = b.call_method(Some("no.such.name"), "/", None, "Foo", &());
    assert!(e.unwrap_err().has_name(names::SD_BUS_ERROR_SERVICE_UNKNOWN));
    Ok(())
}

#[test]
fn credentials() -> BusResult {
    let Some(daemon) = Daemon::start("creds") else {
        return Ok(());
    };
    let a = daemon.connect();
    a.request_name(NAME, 0)?;

    let c = a.get_name_creds(NAME, SD_BUS_CREDS_ALL | SD_BUS_CREDS_AUGMENT)?;
    assert_eq!(c.unique_name(), Ok(a.get_unique_name()?.as_str()));
    assert_eq!(c.pid(), Ok(std::process::id() as i32));
    // The bus itself only tells one of these.
    assert_eq!(c.euid(), Ok(nix::unistd::getuid().as_raw()));
    assert_eq!(c.uid(), Ok(nix::unistd::getuid().as_raw()));
    assert_eq!(c.augmented & SD_BUS_CREDS_EUID, 0);
    assert_ne!(c.augmented & SD_BUS_CREDS_UID, 0);
    assert!(c.exe().unwrap().contains("daemon"));

    // Without augmentation there is less, and a single field takes a different call.
    let c = a.get_name_creds(NAME, SD_BUS_CREDS_EUID | SD_BUS_CREDS_UID)?;
    assert_eq!(c.euid(), Ok(nix::unistd::getuid().as_raw()));
    assert_eq!(c.uid(), Err(Errno::ENODATA));

    let e = a
        .get_name_creds("no.such.name", SD_BUS_CREDS_PID)
        .unwrap_err();
    assert!(e.has_name(names::SD_BUS_ERROR_NAME_HAS_NO_OWNER), "{e:?}");

    let c = a.get_name_creds(DRIVER, SD_BUS_CREDS_PID)?;
    assert_eq!(c.pid(), Ok(daemon.child.id() as i32));
    Ok(())
}

#[test]
fn monitor() -> BusResult {
    let Some(daemon) = Daemon::start("monitor") else {
        return Ok(());
    };
    let (a, m) = (daemon.connect(), daemon.connect());
    a.ensure_running()?;
    m.become_monitor(&["interface='foo.bar'".into()])?;
    m.set_monitor(true);
    assert_eq!(m.can_send(b's'), Ok(false));

    let e = a.call_method(Some("no.such.name"), "/", Some("foo.bar"), "Foo", &("x",));
    assert!(e.is_err());
    let seen = next(&m);
    assert!(seen.is_method_call(Some("foo.bar"), Some("Foo")));
    assert_eq!(seen.destination(), Some("no.such.name"));
    assert_eq!(seen.sender(), a.unique_name().as_deref());
    Ok(())
}

/// test-bus-track.c
#[test]
fn track() -> BusResult {
    let Some(daemon) = Daemon::start("track") else {
        return Ok(());
    };
    let (a, b) = (daemon.connect(), daemon.connect());
    let name_a = a.get_unique_name()?;
    let name_b = b.get_unique_name()?;

    // Watch b's name from a, and a's own.
    let mut x = Track::new(&a)?;
    x.add_name(&name_b)?;
    let mut y = Track::new(&a)?;
    y.add_name(&name_a)?;

    let mut z = Track::new(&a)?;
    assert!(!z.contains(&name_a) && !z.remove_name(&name_a));
    for _ in 0..3 {
        z.add_name(&name_a)?;
    }
    assert_eq!(z.set_recursive(true), Err(Errno::EBUSY));
    assert_eq!(z.count_name(&name_a), 1);
    assert!(z.remove_name(&name_a));
    assert!(!z.contains(&name_a) && !z.remove_name(&name_a));

    z.set_recursive(true)?;
    for _ in 0..3 {
        z.add_name(&name_a)?;
    }
    assert_eq!(z.set_recursive(false), Err(Errno::EBUSY));
    assert_eq!(z.to_strv(), [name_a.as_str(); 3]);
    for left in [2, 1, 0] {
        assert!(z.remove_name(&name_a));
        assert_eq!(z.count_name(&name_a), left);
    }
    assert!(!z.remove_name(&name_a));
    let e = z.add_name("no.such.name").unwrap_err();
    assert!(e.has_name(names::SD_BUS_ERROR_NAME_HAS_NO_OWNER));
    assert!(z.is_empty());

    b.close();
    while !x.process(&next(&a)) {
        assert!(!x.is_empty());
    }

    // The connection breaking down has the same effect.
    nix::sys::socket::shutdown(a.fd()?, nix::sys::socket::Shutdown::Both).unwrap();
    while !y.process(&next(&a)) {
        assert!(!y.is_empty());
    }
    Ok(())
}
