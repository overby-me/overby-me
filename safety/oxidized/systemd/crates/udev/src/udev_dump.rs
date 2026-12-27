//! `src/udev/udev-dump.c`

use std::io::Write;

use indexmap::IndexMap;
use sd_basic::Result;
use sd_basic::devnum_util::format_devnum;
use sd_basic::path_util::path_simplify;
use sd_basic::stat_util::MODE_INVALID;
use sd_basic::string_util::enabled_disabled;
use sd_basic::user_util::{GID_INVALID, UID_INVALID, gid_to_name, uid_to_name};
use sd_shared::ansi_color::{ansi_highlight, ansi_normal};
use sd_varlink::json::{Builder, FormatFlags, Value, dump};

use crate::udev_event::{RunCommand, UdevEvent};

fn event_cache_written_value(values: &mut IndexMap<String, String>, attr: &str, value: &str) {
    values.insert(path_simplify(attr), value.to_owned());
}

pub fn event_cache_written_sysattr(event: &mut UdevEvent, attr: &str, value: &str) {
    event_cache_written_value(&mut event.written_sysattrs, attr, value);
}

pub fn event_cache_written_sysctl(event: &mut UdevEvent, attr: &str, value: &str) {
    event_cache_written_value(&mut event.written_sysctls, attr, value);
}

/// What the rules assigned, or else what the device node has.
struct Ownership {
    uid: Option<libc::uid_t>,
    gid: Option<libc::gid_t>,
    mode: Option<libc::mode_t>,
}

impl Ownership {
    fn new(event: &UdevEvent) -> Self {
        let dev = &event.dev;
        Self {
            uid: Some(event.uid)
                .filter(|u| *u != UID_INVALID)
                .or_else(|| dev.devnode_uid().ok()),
            gid: Some(event.gid)
                .filter(|g| *g != GID_INVALID)
                .or_else(|| dev.devnode_gid().ok()),
            mode: Some(event.mode)
                .filter(|m| *m != MODE_INVALID)
                .or_else(|| dev.devnode_mode().ok()),
        }
    }
}

fn sorted(mut l: Vec<String>) -> Vec<String> {
    l.sort();
    l
}

fn node_kind(subsystem: Option<&str>) -> &'static str {
    if subsystem == Some("block") {
        "block"
    } else {
        "char"
    }
}

fn run_type(command: RunCommand) -> &'static str {
    if command == RunCommand::Program {
        "program"
    } else {
        "builtin"
    }
}

/// An array of objects with two strings each, or null.
fn build_pairs<'a>(names: [&str; 2], pairs: impl Iterator<Item = (&'a str, &'a str)>) -> Value {
    let l: Vec<Value> = pairs
        .map(|(a, b)| {
            Builder::new()
                .string(names[0], a)
                .string(names[1], b)
                .build()
        })
        .collect();
    if l.is_empty() {
        Value::Null
    } else {
        Value::Array(l)
    }
}

fn build_strings<'a>(names: [&str; 2], map: &'a IndexMap<String, String>) -> Value {
    build_pairs(
        names,
        map.iter()
            .map(|(k, v): (&'a String, &'a String)| (k.as_str(), v.as_str())),
    )
}

fn build_node(event: &UdevEvent, devname: &str, subsystem: Option<&str>) -> Value {
    let dev = &event.dev;
    let ownership = Ownership::new(event);

    let mut owner = Builder::new();
    if let Some(uid) = ownership.uid {
        owner = owner
            .unsigned("uid", uid)
            .string("userName", uid_to_name(uid).as_str());
    }
    if let Some(gid) = ownership.gid {
        owner = owner
            .unsigned("gid", gid)
            .string("groupName", gid_to_name(gid).as_str());
    }

    let mut node = Builder::new()
        .string("path", devname)
        .string("type", node_kind(subsystem));
    if let Ok(devnum) = dev.devnum() {
        node = node.devnum("rdev", devnum);
    }
    if ownership.uid.is_some() || ownership.gid.is_some() {
        node = node.pair("owner", owner.build());
    }
    if let Some(mode) = ownership.mode {
        node = node.string("mode", format!("{:04o}", mode & !libc::S_IFMT).as_str());
    }
    let links = sorted(dev.devlinks());
    if !links.is_empty() {
        node = node
            .integer("symlinkPriority", dev.devlink_priority().unwrap_or(0))
            .strv("symlinks", links);
    }
    node.non_null(
        "securityLabels",
        build_strings(["name", "label"], &event.seclabel_list),
    )
    .boolean("inotifyWatch", event.inotify_watch)
    .build()
}

fn build_event(event: &UdevEvent) -> Value {
    let dev = &event.dev;
    let subsystem = dev.subsystem().ok();
    let mut v = Builder::new()
        .string("path", dev.devpath().as_str())
        .non_null("name", dev.sysname().ok())
        .non_null("number", dev.sysnum_unsigned().ok())
        .non_null("id", dev.device_id().ok())
        .non_null("subsystem", subsystem.clone())
        .non_null("driverSubsystem", dev.driver_subsystem().ok())
        .non_null("type", dev.devtype().ok())
        .non_null("driver", dev.driver().ok());

    if let Ok(devname) = dev.devname() {
        v = v.pair("node", build_node(event, &devname, subsystem.as_deref()));
    }

    if let Ok(ifindex) = dev.ifindex() {
        let netif = Builder::new()
            .integer("index", ifindex)
            .string_non_empty("name", event.name.as_deref())
            .strv_non_empty("alternativeNames", sorted(event.altnames.clone()));
        v = v.pair("networkInterface", netif.build());
    }

    v.non_null(
        "sysfsAttributes",
        build_strings(["path", "value"], &event.written_sysattrs),
    )
    .non_null(
        "sysctl",
        build_strings(["path", "value"], &event.written_sysctls),
    )
    .strv_non_empty("tags", sorted(dev.tags()))
    .strv_non_empty("currentTags", sorted(dev.current_tags()))
    .strv_non_empty("properties", sorted(dev.properties_strv()))
    .non_null(
        "queuedCommands",
        build_pairs(
            ["type", "command"],
            event
                .run_list
                .iter()
                .map(|(cmd, t)| (run_type(*t), cmd.as_str())),
        ),
    )
    .build()
}

/// The result as text, one title with some lines below for each thing.
struct Text(String);

impl Text {
    fn title(&mut self, title: &str) {
        self.title_with(title, "");
    }

    fn title_with(&mut self, title: &str, suffix: &str) {
        self.0 += &format!("{}{title}:{}{suffix}\n", ansi_highlight(), ansi_normal());
    }

    fn line(&mut self, line: &str) {
        self.0 += &format!("  {line}\n");
    }

    fn entry(&mut self, title: &str, value: Result<String>) {
        if let Ok(value) = value {
            self.title(title);
            self.line(&value);
        }
    }

    fn list(&mut self, title: &str, lines: impl IntoIterator<Item = String>) {
        let mut lines = lines.into_iter().peekable();
        if lines.peek().is_some() {
            self.title(title);
            lines.for_each(|l| self.line(&l));
        }
    }

    fn pairs(&mut self, title: &str, map: &IndexMap<String, String>) {
        self.list(title, map.iter().map(|(k, v)| format!("{k} : {v}")));
    }
}

fn format_event(event: &UdevEvent) -> String {
    let dev = &event.dev;
    let subsystem = dev.subsystem();
    let mut f = Text(String::new());

    f.entry("Device path", Ok(dev.devpath()));
    f.entry("Device name", dev.sysname());
    f.entry("Device number", dev.sysnum());
    f.entry("Device ID", dev.device_id());
    let driver_subsystem = dev
        .driver_subsystem()
        .map_or(String::new(), |d| format!(" ({d})"));
    f.entry(
        "Subsystem",
        subsystem.clone().map(|s| s + &driver_subsystem),
    );
    f.entry("Device type", dev.devtype());
    f.entry("Device driver", dev.driver());

    if let Ok(devname) = dev.devname() {
        let kind = node_kind(subsystem.ok().as_deref());
        f.entry(
            "Device node",
            dev.devnum()
                .map(|d| format!("{devname} ({kind} {})", format_devnum(d))),
        );
        let ownership = Ownership::new(event);
        f.list(
            "Device node owner user",
            ownership
                .uid
                .map(|uid| format!("{} (uid={uid})", uid_to_name(uid))),
        );
        f.list(
            "Device node owner group",
            ownership
                .gid
                .map(|gid| format!("{} (gid={gid})", gid_to_name(gid))),
        );
        f.list(
            "Device node permission",
            ownership.mode.map(|mode| format!("{mode:04o}")),
        );
        let links = dev.devlinks();
        if !links.is_empty() {
            let priority = dev.devlink_priority().unwrap_or(0);
            f.title_with("Device node symlinks", &format!(" (priority={priority})"));
            links.iter().for_each(|l| f.line(l));
        }
        f.pairs("Device node security label", &event.seclabel_list);
        f.entry(
            "Inotify watch",
            Ok(enabled_disabled(event.inotify_watch).to_owned()),
        );
    }

    if let Ok(ifindex) = dev.ifindex() {
        f.entry("Network interface index", Ok(ifindex.to_string()));
        f.list(
            "Network interface name",
            event.name.clone().filter(|n| !n.is_empty()),
        );
        f.list(
            "Alternative interface names",
            sorted(event.altnames.clone()),
        );
    }

    f.pairs("Written sysfs attributes", &event.written_sysattrs);
    f.pairs("Written sysctl entries", &event.written_sysctls);
    f.list("Tags", dev.tags());
    f.list("Current Tags", dev.current_tags());
    f.list("Properties", sorted(dev.properties_strv()));
    f.list(
        "Queued commands",
        event
            .run_list
            .iter()
            .map(|(cmd, t)| format!("RUN{{{}}} : {cmd}", run_type(*t))),
    );
    f.0
}

/// Shows what the rules made of the event so far. As in C, nobody hears of errors while writing.
pub fn dump_event(event: &UdevEvent, flags: FormatFlags, f: &mut impl Write) {
    if flags.enabled() {
        let _ = dump(Some(&build_event(event)), flags, f);
    } else {
        let _ = f.write_all(format_event(event).as_bytes());
    }
}
