//! Sets properties of transient units, and compares the unit file, the value of the property after
//! loading, and the errors with what upstream's manager answered to the same in a VM.

use std::fmt::Write;

use sd_basic::log::{LOG_DEBUG, LOG_EMERG, log_set_max_level};
use sd_basic::pcre2_util::dlopen_pcre2;
use sd_basic::unit_def::UnitType;
use sd_bus::bus_signature::signature_element_length;
use sd_bus::names::BUS_ERROR_BAD_UNIT_SETTING;
use sd_bus::{Basic, BusResult, DumpFlags, Message, MessageType, VtableEntry};
use serde_json::Value;

use crate::dbus_unit::{bus_unit_set_properties, bus_unit_validate_load_state};
use crate::dbus_util::{BusObject, BusVtable};
use crate::manager::{Manager, manager_dispatch_load_queue, test_manager};
use crate::unit::{UnitIdx, UnitWriteFlags, manager_setup_transient_unit, unit_add_to_load_queue};

const HEADER: &str =
    "# This is a transient unit file, created programmatically via the systemd API. Do not edit.\n";

type Arguments<'a> = std::slice::Iter<'a, &'a str>;

/// The syntax of `busctl call`: numbers of elements in front of arrays, types in front of variants.
fn append(m: &mut Message, signature: &str, args: &mut Arguments<'_>) {
    let mut rest = signature;
    while !rest.is_empty() {
        let (element, r) = rest.split_at(signature_element_length(rest).unwrap());
        rest = r;
        let mut next = || *args.next().unwrap();
        match element.as_bytes()[0] {
            b'y' => m.append(&next().parse::<u8>().unwrap()),
            b'b' => m.append(&sd_basic::parse_util::parse_boolean(next()).unwrap()),
            b'q' => m.append(&next().parse::<u16>().unwrap()),
            b'i' => m.append(&next().parse::<i32>().unwrap()),
            b'u' => m.append(&next().parse::<u32>().unwrap()),
            b'x' => m.append(&next().parse::<i64>().unwrap()),
            b't' => m.append(&next().parse::<u64>().unwrap()),
            b's' => m.append_basic(Basic::String(next())),
            b'v' => {
                let contents = next();
                m.with_container(b'v', contents, |m| {
                    append(m, contents, args);
                    sd_basic::Result::Ok(())
                })
            }
            b'a' => {
                let n: usize = next().parse().unwrap();
                m.with_container(b'a', &element[1..], |m| {
                    (0..n).for_each(|_| append(m, &element[1..], args));
                    sd_basic::Result::Ok(())
                })
            }
            b'(' => {
                let contents = &element[1..element.len() - 1];
                m.with_container(b'r', contents, |m| {
                    append(m, contents, args);
                    sd_basic::Result::Ok(())
                })
            }
            t => panic!("type {t}"),
        }
        .unwrap();
    }
}

fn vtables(t: UnitType) -> Vec<&'static BusVtable> {
    use crate::{
        dbus_automount::*, dbus_cgroup::*, dbus_execute::*, dbus_kill::*, dbus_mount::*,
        dbus_path::*, dbus_scope::*, dbus_service::*, dbus_slice::*, dbus_socket::*, dbus_timer::*,
    };
    match t {
        UnitType::Service => vec![
            &BUS_SERVICE_VTABLE,
            &BUS_CGROUP_VTABLE,
            &BUS_EXEC_VTABLE,
            &BUS_KILL_VTABLE,
        ],
        UnitType::Socket => vec![
            &BUS_SOCKET_VTABLE,
            &BUS_CGROUP_VTABLE,
            &BUS_EXEC_VTABLE,
            &BUS_KILL_VTABLE,
        ],
        UnitType::Mount => vec![
            &BUS_MOUNT_VTABLE,
            &BUS_CGROUP_VTABLE,
            &BUS_EXEC_VTABLE,
            &BUS_KILL_VTABLE,
        ],
        UnitType::Automount => vec![&BUS_AUTOMOUNT_VTABLE],
        UnitType::Timer => vec![&BUS_TIMER_VTABLE],
        UnitType::Path => vec![&BUS_PATH_VTABLE],
        UnitType::Slice => vec![&BUS_SLICE_VTABLE, &BUS_CGROUP_VTABLE],
        UnitType::Scope => vec![&BUS_SCOPE_VTABLE, &BUS_CGROUP_VTABLE, &BUS_KILL_VTABLE],
        _ => vec![],
    }
}

/// What `busctl --json=short get-property` prints, `None` if there is no such property.
fn get_property(m: &mut Manager, u: UnitIdx, name: &str) -> Option<BusResult<Value>> {
    let entries = vtables(m[u].unit_type())
        .into_iter()
        .flat_map(|v| v.entries);
    let p = entries.into_iter().find_map(|e| match e {
        VtableEntry::Property(p) if p.member == name => Some(p),
        _ => None,
    })?;
    let mut reply = Message::new(MessageType::MethodCall);
    let r = reply.with_container(b'v', p.signature, |reply| {
        (p.get)(m, &BusObject::Unit(u), reply)
    });
    Some(r.map(|()| {
        reply.seal(1, 0).unwrap();
        reply.dump_json(DumpFlags::empty()).unwrap()["data"][0].take()
    }))
}

/// Properties the units got in the VM before the one in question, and what that wrote.
fn base(kind: &str) -> (&'static [&'static [&'static str]], &'static str) {
    const SLEEP: &[&str] = &[
        "ExecStart",
        "a(sasb)",
        "1",
        "/bin/sleep",
        "2",
        "/bin/sleep",
        "infinity",
        "false",
    ];
    match kind {
        "service" => (
            &[&["Type", "s", "oneshot"], SLEEP],
            "[Service]\nType=oneshot\nExecStart=\nExecStart=\"/bin/sleep\" \"infinity\"\n",
        ),
        "socket" => (
            &[&["Listen", "a(ss)", "1", "Stream", "/run/pN.sock"]],
            "[Socket]\nListenStream=/run/pN.sock\n",
        ),
        "timer" => (
            &[&["TimersMonotonic", "a(st)", "1", "OnActiveSec", "3600000000"]],
            "[Timer]\nOnActiveSec=1h\n",
        ),
        "path" => (
            &[&["Paths", "a(ss)", "1", "PathExists", "/nonexistent"]],
            "[Path]\nPathExists=/nonexistent\n",
        ),
        "mount" => (
            &[
                &["What", "s", "tmpfs"],
                &["Where", "s", "/mnt/pN"],
                &["Type", "s", "tmpfs"],
            ],
            "[Mount]\nWhat=tmpfs\nWhere=/mnt/pN\nType=tmpfs\n",
        ),
        "automount" => (
            &[&["Where", "s", "/mnt/pN"]],
            "[Automount]\nWhere=/mnt/pN\n",
        ),
        "slice" | "scope" => (&[], ""),
        _ => panic!("{kind}"),
    }
}

/// The message has to be `a(sv)`.
fn set_properties(m: &mut Manager, name: &str, message: &Message) -> BusResult<UnitIdx> {
    let u = manager_setup_transient_unit(m, name)?;
    bus_unit_set_properties(m, u, message, UnitWriteFlags::RUNTIME, false)?;
    unit_add_to_load_queue(m, u);
    manager_dispatch_load_queue(m);
    bus_unit_validate_load_state(m, u)?;
    Ok(u)
}

/// Properties that are not what was set once the unit has started, which it only did in the VM.
const CHANGED_BY_START: [(&str, &str); 2] = [("service", "WatchdogUSec"), ("mount", "Options")];

#[test]
fn as_upstream() {
    log_set_max_level(LOG_EMERG);
    let dir = std::env::temp_dir().join(format!("dbus-props-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut process = std::process::Command::new("sleep")
        .arg("infinity")
        .spawn()
        .unwrap();
    let pid = process.id().to_string();

    let have_pcre2 = dlopen_pcre2(LOG_DEBUG).is_ok();
    if !have_pcre2 {
        eprintln!("libpcre2 is not available, skipping LogFilterPatterns");
    }
    let mut m = test_manager();
    m.lookup_paths.transient = Some(dir.to_str().unwrap().into());

    let mut differences = String::new();
    for (n, line) in include_str!("dbus_props.jsonl").lines().enumerate() {
        // Units of all probes live side by side.
        let line = line.replace("pN", &format!("p{n}"));
        let probe: Value = serde_json::from_str(&line).unwrap();
        let text = |field: &str| probe[field].as_str().unwrap();
        let kind = text("kind");
        // Several properties are separated by ";;", the value is that of the last one.
        let args: Vec<&str> = probe["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap())
            .collect();
        let last_property = args.rsplit(|a| *a == ";;").next().unwrap()[0];
        if last_property == "LogFilterPatterns" && !have_pcre2 {
            continue;
        }

        let (properties, base_text) = base(kind);
        let properties = properties.iter().map(|p| {
            p.iter()
                .map(|a| a.replace("pN", &format!("p{n}")))
                .collect()
        });
        let properties: Vec<Vec<String>> = properties.collect();
        let properties = properties
            .iter()
            .map(|p| p.iter().map(String::as_str).collect::<Vec<_>>());
        let base_text = base_text.replace("pN", &format!("p{n}"));
        let pids: &[&str] = &["PIDs", "au", "1", &pid];
        let pids = (kind == "scope").then_some(pids);
        let mut message = Message::new(MessageType::MethodCall);
        message
            .with_container(b'a', "(sv)", |message| {
                properties.for_each(|p| append(message, "(sv)", &mut p.iter()));
                for p in pids.into_iter().chain(args.split(|a| *a == ";;")) {
                    append(message, "(sv)", &mut p.iter());
                }
                sd_basic::Result::Ok(())
            })
            .unwrap();
        message.seal(1, 0).unwrap();

        let name = match kind {
            "mount" | "automount" => format!("mnt-p{n}.{kind}"),
            _ => format!("p{n}.{kind}"),
        };
        let mut compare = |what: &str, ours: &str, theirs: &str| {
            if ours != theirs {
                let _ = writeln!(
                    differences,
                    "{kind} {args:?}: {what}\n  is        {ours:?}\n  should be {theirs:?}"
                );
            }
        };

        match set_properties(&mut m, &name, &message) {
            // The unit had another name in the VM.
            Err(e) if e.name == BUS_ERROR_BAD_UNIT_SETTING => {
                compare("error", &e.name, text("error").split(' ').next().unwrap());
            }
            Err(e) => compare("error", &format!("{} {}", e.name, e.message), text("error")),
            Ok(u) => {
                compare("error", "", text("error"));
                let file = std::fs::read_to_string(dir.join(&name)).unwrap();
                compare(
                    "file",
                    &file,
                    &format!("{HEADER}{base_text}{}", text("file")),
                );

                if !CHANGED_BY_START.contains(&(kind, last_property)) {
                    let value = get_property(&mut m, u, last_property);
                    let value = value.map_or_else(String::new, |v| v.unwrap().to_string());
                    compare("value", &value, text("get"));
                }
            }
        }
    }

    process.kill().unwrap();
    process.wait().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(differences.is_empty(), "{differences}");
}
