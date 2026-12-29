//! The replies of the reference manager to the same calls, recorded with varlinkctl in a VM. The
//! calls go through a socket and the event loop.

use std::sync::atomic::{AtomicU32, Ordering};

use sd_basic::config::HAVE_APPARMOR;
use sd_basic::log::LOG_DEBUG;
use sd_basic::pcre2_util::dlopen_pcre2;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::time::USEC_PER_MSEC;
use sd_varlink::json::{self, merge_object};
use sd_varlink::{Reply, Step};
use serde_json::json;

use super::*;
use crate::job::{JobIdx, JobType, job_install, job_new};
use crate::manager::{ManagerObjective, ManagerTestRunFlags, manager_new};
use crate::unit::unit_new_for_name;

fn manager() -> Box<Manager> {
    let flags = ManagerTestRunFlags::MINIMAL | ManagerTestRunFlags::DONT_OPEN_EXECUTOR;
    manager_new(RuntimeScope::System, flags).expect("no manager for tests")
}

/// Sets the servers up on addresses of their own, and connects to one of them.
fn connect(m: &mut Manager, server: ServerField) -> Varlink {
    static N: AtomicU32 = AtomicU32::new(0);
    let address = format!(
        "@oxidized-core-varlink-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    );
    manager_setup_varlink_server(m).unwrap();
    manager_setup_varlink_metrics_server(m).unwrap();
    varlink_server_listen_many_idempotent(m, server, true, &[&address]).unwrap();
    Varlink::connect_address(&address).unwrap()
}

/// Runs the event loop until the client has something to say.
fn next_reply(m: &mut Manager, client: &mut Varlink) -> Reply {
    for _ in 0..1000 {
        match client.process().expect("the connection failed") {
            Step::Reply(reply) => return reply,
            Step::Progress => continue,
            Step::Idle => {}
        }
        sd_event::run(m, 0).unwrap();
        let _ = client.wait(USEC_PER_MSEC);
        client.handle_revents(libc::POLLIN | libc::POLLOUT);
    }
    panic!("no reply");
}

fn call(
    m: &mut Manager,
    client: &mut Varlink,
    method: &str,
    parameters: Value,
) -> (Option<String>, Value) {
    client.invoke(method, parameters).unwrap();
    let reply = next_reply(m, client);
    (reply.error_id, reply.parameters)
}

fn collect(m: &mut Manager, client: &mut Varlink, method: &str, parameters: Value) -> Vec<Reply> {
    client.observe(method, parameters).unwrap();
    let mut replies = Vec::new();
    loop {
        replies.push(next_reply(m, client));
        if !replies.last().is_some_and(Reply::continues) {
            return replies;
        }
    }
}

/// As a transaction does it.
fn unit_with_job(m: &mut Manager) -> (UnitIdx, JobIdx) {
    let u = unit_new_for_name(m, "a.target").unwrap();
    let j = job_new(m, u, JobType::Start);
    let id = m[j].id;
    m.jobs.insert(id, j);
    (u, job_install(m, j))
}

const INVALID: &str = "org.varlink.service.InvalidParameter";
const NOT_SUPPORTED: &str = "io.systemd.Unit.PropertyNotSupported";
const NO_SUCH_UNIT: &str = "io.systemd.Unit.NoSuchUnit";
const NO_SUCH_JOB: &str = "io.systemd.Job.NoSuchJob";
const BAD_SERVICE: &str = "io.systemd.UserDatabase.BadService";

#[test]
fn errors_are_those_of_upstream() {
    let m = &mut *manager();
    let mut client = connect(m, |v| &mut v.server);

    let service = json!({"Type": "oneshot", "ExecStart": [{"path": "/bin/true"}]});
    let transient = |rest: Value| {
        let mut context = json!({"ID": "t.service", "Service": service});
        merge_object(&mut context, &rest).unwrap();
        json!({ "context": context })
    };
    let set = |rest: Value| {
        let mut v = json!({"runtime": true, "name": "t.service", "properties": {}});
        merge_object(&mut v, &rest).unwrap();
        v
    };
    let parameter = |name: &str| json!({ "parameter": name });
    let property = |name: &str| json!({ "property": name });

    let list = "io.systemd.Unit.List";
    let start = "io.systemd.Unit.StartTransient";
    let set_properties = "io.systemd.Unit.SetProperties";
    let user = "io.systemd.UserDatabase.GetUserRecord";
    let cases = [
        (
            list,
            json!({}),
            "org.varlink.service.ExpectedMore",
            json!({}),
        ),
        (list, json!({"name": ""}), INVALID, parameter("name")),
        (
            list,
            json!({"name": "user@.service"}),
            INVALID,
            parameter("name"),
        ),
        (list, json!({"foo": 1}), INVALID, parameter("foo")),
        (list, json!({"pid": {"pid": -1}}), INVALID, parameter("pid")),
        (
            list,
            json!({"cgroup": "init.scope"}),
            INVALID,
            parameter("cgroup"),
        ),
        (
            list,
            json!({"cgroup": "/a/../init.scope"}),
            INVALID,
            parameter("cgroup"),
        ),
        (
            list,
            json!({"cgroup": "/nonexistent/foo"}),
            NO_SUCH_UNIT,
            parameter("cgroup"),
        ),
        (
            list,
            json!({"invocationID": "11111111111111111111111111111111"}),
            NO_SUCH_UNIT,
            parameter("invocationID"),
        ),
        (
            set_properties,
            json!({"runtime": true, "properties": {}}),
            INVALID,
            parameter("name"),
        ),
        (
            set_properties,
            set(json!({"runtime": false})),
            NOT_SUPPORTED,
            property("runtime"),
        ),
        (
            set_properties,
            set(json!({"properties": {"LoadState": "x"}})),
            NOT_SUPPORTED,
            property("LoadState"),
        ),
        (
            set_properties,
            set(json!({"properties": {"Markers": ["foo"]}})),
            INVALID,
            parameter("properties"),
        ),
        (
            set_properties,
            set(json!({"properties": {"Markers": ["+needs-restart", "needs-start"]}})),
            INVALID,
            parameter("properties"),
        ),
        (
            "io.systemd.Job.List",
            json!({}),
            "org.varlink.service.ExpectedMore",
            json!({}),
        ),
        (
            "io.systemd.Job.List",
            json!({"id": 0}),
            INVALID,
            parameter("id"),
        ),
        (
            "io.systemd.Job.List",
            json!({"id": 999_999}),
            NO_SUCH_JOB,
            parameter("id"),
        ),
        (
            "io.systemd.Job.List",
            json!({"unit": "non-existent.service"}),
            NO_SUCH_JOB,
            parameter("unit"),
        ),
        ("io.systemd.Job.Cancel", json!({}), INVALID, parameter("id")),
        (
            "io.systemd.Job.Cancel",
            json!({"id": 999_999}),
            NO_SUCH_JOB,
            parameter("id"),
        ),
        (
            "io.systemd.Manager.Describe",
            json!({"a": 1}),
            INVALID,
            parameter("a"),
        ),
        (
            "io.systemd.Manager.SoftReboot",
            json!({"root": "x"}),
            INVALID,
            parameter("root"),
        ),
        (start, json!({}), INVALID, parameter("context")),
        (start, json!({"context": {}}), INVALID, parameter("context")),
        (
            start,
            json!({"context": {"ID": "foo"}}),
            INVALID,
            parameter("context"),
        ),
        (
            start,
            json!({"context": {"ID": "t.target"}}),
            "io.systemd.Unit.UnitTypeNotSupported",
            json!({}),
        ),
        (
            start,
            transient(json!({"Wants": ["x"]})),
            NOT_SUPPORTED,
            property("Wants"),
        ),
        (
            start,
            transient(json!({"Exec": {"AmbientCapabilities": ["cap_net_raw"]}})),
            NOT_SUPPORTED,
            property("Exec.AmbientCapabilities"),
        ),
        (
            start,
            transient(json!({"Service": {"Restart": "always"}})),
            NOT_SUPPORTED,
            property("Service.Restart"),
        ),
        (
            start,
            transient(json!({"Service": {"Type": "foo"}})),
            INVALID,
            parameter("context"),
        ),
        (
            start,
            transient(json!({"Exec": {"User": "a/b"}})),
            INVALID,
            parameter("context"),
        ),
        (
            start,
            transient(json!({"Exec": {"UMask": -1}})),
            INVALID,
            parameter("context"),
        ),
        (
            start,
            transient(json!({"Exec": {"SetCredential": [{"id": "a", "value": "!!"}]}})),
            INVALID,
            parameter("context"),
        ),
        (
            start,
            transient(json!({"Service": {"StandardInputFileDescriptor": 0}})),
            INVALID,
            parameter("Service.StandardInputFileDescriptor"),
        ),
        (
            user,
            json!({"userName": "foo", "service": "x"}),
            BAD_SERVICE,
            json!({}),
        ),
        (
            user,
            json!({"userName": "foo"}),
            INVALID,
            parameter("service"),
        ),
    ];
    for (method, parameters, error_id, expected) in cases {
        let what = format!("{method} {parameters}");
        let reply = call(m, &mut client, method, parameters);
        assert_eq!(reply, (Some(error_id.to_owned()), expected), "{what}");
    }
    manager_varlink_done(m);
}

#[test]
fn jobs_are_listed_and_canceled() {
    let m = &mut *manager();
    let mut client = connect(m, |v| &mut v.server);
    let none = collect(m, &mut client, "io.systemd.Job.List", json!({}));
    assert_eq!(none[0].error_id.as_deref(), Some(NO_SUCH_JOB));

    let (_, j) = unit_with_job(m);
    let id = m[j].id;
    let expected = json!({"Id": id, "Unit": "a.target", "JobType": "start", "State": "waiting"});
    for parameters in [
        json!({"id": id}),
        json!({"unit": "a.target"}),
        json!({"id": id, "unit": "a.target"}),
    ] {
        assert_eq!(
            call(m, &mut client, "io.systemd.Job.List", parameters),
            (None, expected.clone())
        );
    }
    let all = collect(m, &mut client, "io.systemd.Job.List", json!({}));
    assert_eq!(
        all.iter().map(|r| &r.parameters).collect::<Vec<_>>(),
        [&expected]
    );

    assert_eq!(
        call(m, &mut client, "io.systemd.Job.Cancel", json!({"id": id})),
        (None, json!({}))
    );
    assert!(!m.job_exists(j));
    manager_varlink_done(m);
}

#[test]
fn the_reply_to_a_reload_comes_after_it() {
    let m = &mut *manager();
    let mut client = connect(m, |v| &mut v.server);
    client
        .invoke("io.systemd.Manager.Reload", json!({}))
        .unwrap();
    for _ in 0..100 {
        while matches!(client.process().unwrap(), Step::Progress) {}
        sd_event::run(m, USEC_PER_MSEC).unwrap();
    }
    assert_eq!(m.objective, ManagerObjective::Reload);
    assert!(m.varlink.pending_reload_message.is_some());

    // The other client is told that it cannot be remembered as well.
    let mut other = connect(m, |v| &mut v.server);
    let (error_id, parameters) = call(m, &mut other, "io.systemd.Manager.Reload", json!({}));
    assert_eq!(
        (error_id.as_deref(), &parameters["errnoName"]),
        (Some("io.systemd.System"), &json!("EBUSY"))
    );

    manager_varlink_send_pending_reload_message(m);
    let reply = next_reply(m, &mut client);
    assert_eq!((reply.error_id, reply.parameters), (None, json!({})));
    manager_varlink_done(m);
}

#[test]
fn a_client_that_leaves_is_forgotten() {
    let m = &mut *manager();
    let mut client = connect(m, |v| &mut v.server);
    let _ = call(m, &mut client, "io.systemd.service.Ping", json!({}));
    let link = m.varlink.server.as_ref().unwrap().server.links()[0].clone();

    let (u, j) = unit_with_job(m);
    m[j].varlink = Some(link.clone());
    m[u].varlink_unit_change = Some(link.clone());
    m.varlink.managed_oom_link = Some(link);

    drop(client);
    for _ in 0..20 {
        sd_event::run(m, USEC_PER_MSEC).unwrap();
    }
    assert!(m[j].varlink.is_none() && m[u].varlink_unit_change.is_none());
    assert!(m.varlink.managed_oom_link.is_none());
    assert_eq!(
        m.varlink
            .server
            .as_ref()
            .unwrap()
            .server
            .current_connections(),
        0
    );
    manager_varlink_done(m);
}

/// Everything that can be asked for without parameters has an answer, on whatever system.
#[test]
fn the_manager_describes_itself() {
    let m = &mut *manager();
    unit_new_for_name(m, "a.target").unwrap();
    unit_new_for_name(m, "a.service").unwrap();
    let mut client = connect(m, |v| &mut v.server);
    let (error_id, v) = call(m, &mut client, "io.systemd.Manager.Describe", json!({}));
    assert_eq!(error_id, None);
    assert_eq!(v["runtime"]["Version"], "262.2");
    assert_eq!(v["runtime"]["ReloadCount"], 0);

    let units = collect(m, &mut client, "io.systemd.Unit.List", json!({}));
    assert_eq!(units.len(), m.all_units().len());

    let mut client = connect(m, |v| &mut v.metrics_server);
    for method in ["io.systemd.Metrics.List", "io.systemd.Metrics.Describe"] {
        let replies = collect(m, &mut client, method, json!({}));
        assert!(replies.iter().all(|r| r.error_id.is_none()));
        let names: Vec<&Value> = replies.iter().map(|r| &r.parameters["name"]).collect();
        assert_eq!(
            names.first(),
            Some(&&json!("io.systemd.Manager.ActiveTimestamp"))
        );
        assert!(names.contains(&&json!("io.systemd.Manager.Version")));
    }
    manager_varlink_done(m);
}

/// A manager that executes itself again listens on the same sockets afterwards.
#[test]
fn sockets_survive_reexecution() {
    let m = &mut *manager();
    let _client = connect(m, |v| &mut v.server);
    let (mut f, mut fds) = (String::new(), FdSet::new());
    manager_varlink_serialize(m, &mut f, &mut fds).unwrap();
    manager_varlink_done(m);

    let m = &mut *manager();
    let line = f.lines().next().unwrap();
    let value = line.strip_prefix("varlink-server-").unwrap();
    let address = value
        .strip_prefix("socket-address=")
        .and_then(|v| v.split(' ').next())
        .unwrap()
        .to_owned();
    manager_varlink_deserialize_one(m, false, value, &mut fds).unwrap();
    assert!(fds.is_empty());
    assert!(
        m.varlink
            .server
            .as_ref()
            .unwrap()
            .server
            .contains_socket(&address)
    );
    let mut client = Varlink::connect_address(&address).unwrap();
    assert_eq!(
        call(m, &mut client, "io.systemd.service.Ping", json!({})),
        (None, json!({}))
    );
    manager_varlink_done(m);
}

/// Drops what depends on the system or on other units, and sorts what upstream has in a hash table.
fn comparable(mut context: Value) -> String {
    let environment = [
        "ID",
        "Names",
        "Wants",
        "Requires",
        "Conflicts",
        "Before",
        "After",
        "OnFailure",
        "OnSuccess",
        "RequiresMountsFor",
        "WantsMountsFor",
        "FragmentPath",
        "UnitFilePreset",
    ];
    json::filter(&mut context, &environment).unwrap();
    json::filter(&mut context["Exec"], &["Limits"]).unwrap();
    json::filter(&mut context["CGroup"], &["Slice"]).unwrap();
    for pointer in [
        "/Exec/SystemCallFilter/systemCalls",
        "/Exec/RestrictAddressFamilies/addressFamilies",
    ]
    .into_iter()
    .chain([
        "/CGroup/IPAddressAllow",
        "/CGroup/IPAddressDeny",
        "/Exec/LogFilterPatterns",
    ]) {
        // One that is missing shows up as a difference.
        if let Some(list) = context.pointer_mut(pointer).and_then(Value::as_array_mut) {
            list.sort_by_key(Value::to_string);
        }
    }
    context.to_string().replace(",\"", ",\n\"")
}

/// D-Bus takes any bytes for LogExtraFields=, but JSON has no strings for some of them.
#[test]
fn fields_that_are_no_json_strings_are_refused() {
    let m = &mut *manager();
    let u = unit_new_for_name(m, "a.service").unwrap();
    for (field, e) in [
        (&b"A=\xff"[..], Errno::EUCLEAN),
        (b"A=\0", Errno::EINVAL),
        (b"A=\0\xff", Errno::EINVAL),
    ] {
        m[u].exec_mut().log_extra_fields = vec![field.to_vec()];
        let context = crate::varlink_unit::unit_context_build_json(m, u);
        assert_eq!(context.unwrap_err(), e, "{field:?}");
    }
}

/// A unit with nearly every setting there is: all values, the names of the fields and their order.
#[test]
fn the_context_of_a_unit_is_that_of_upstream() {
    let m = &mut *manager();
    m.lookup_paths.search_path =
        vec![concat!(env!("CARGO_MANIFEST_DIR"), "/src/tests/varlink").to_owned()];
    let u = crate::manager::manager_load_unit(m, Some("full.service"), None).unwrap();
    assert_eq!(m[u].load_error, None);
    let mut ours = crate::varlink_unit::unit_context_build_json(m, u).unwrap();
    if HAVE_APPARMOR {
        // Upstream was built without it for this.
        assert_eq!(ours["Exec"]["AppArmorProfile"]["profile"], "probe");
        json::filter(&mut ours["Exec"], &["AppArmorProfile"]).unwrap();
    }
    let ours = comparable(ours);
    let mut theirs: Value = serde_json::from_str(include_str!("varlink/full.json")).unwrap();
    if dlopen_pcre2(LOG_DEBUG).is_err() {
        eprintln!("libpcre2 is not available, skipping LogFilterPatterns");
        json::filter(&mut theirs["Exec"], &["LogFilterPatterns"]).unwrap();
    }
    let theirs = comparable(theirs);
    let differences: Vec<_> = ours
        .lines()
        .zip(theirs.lines())
        .filter(|(a, b)| a != b)
        .take(8)
        .collect();
    assert!(ours == theirs, "ours, theirs: {differences:#?}");
}
