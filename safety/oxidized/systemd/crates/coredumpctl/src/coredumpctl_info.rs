//! `src/coredump/coredumpctl-info.c`

use std::io::Write;
use std::os::fd::AsFd;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, fstat};
use sd_basic::ansi_color::{
    ansi_grey, ansi_highlight, ansi_highlight_red, ansi_highlight_yellow, ansi_normal,
};
use sd_basic::errno::errno_is_privilege;
use sd_basic::escape::cescape;
use sd_basic::format_util::format_bytes;
use sd_basic::fs_util::access_fd;
use sd_basic::json::Value;
use sd_basic::parse_util::{parse_boolean, parse_pid, safe_atoi, safe_atou64};
use sd_basic::path_util::path_equal_filename;
use sd_basic::sd_messages::SD_MESSAGE_COREDUMP;
use sd_basic::signal_util::{signal_code_to_string, signal_from_string, signal_to_string};
use sd_basic::string_util::strstrip;
use sd_basic::time::{USEC_INFINITY, format_timestamp, format_timestamp_relative};
use sd_basic::user_util::{gid_to_name, parse_gid, parse_uid, uid_to_name};
use sd_basic::{Errno, Result, log_error_errno, log_warning, log_warning_errno, string_table};
use sd_journal::sd_journal::{
    Journal, sd_journal_get_data, sd_journal_get_realtime_usec, sd_journal_set_data_threshold,
};
use sd_shared::format_table::{Cell, CellData, Table};
use sd_varlink::json::{self, Builder, ParseFlags, dump};

use crate::Args;
use crate::coredumpctl_util::{foreach_data, resolve_filename, retrieve};

/// All values, as a field may appear more than once.
fn print_field(file: &mut dyn Write, j: &mut Journal, field: &str) {
    foreach_data(j, |d| {
        if let Some(value) = retrieve(d, field) {
            let _ = writeln!(file, "{value}");
        }
    });
}

struct FileState {
    state: &'static str,
    color: Option<&'static str>,
    size: Option<u64>,
}

fn analyze_coredump_file(path: &str) -> FileState {
    let r = open(path, OFlag::O_PATH | OFlag::O_CLOEXEC, Mode::empty())
        .and_then(|fd| access_fd(fd.as_fd(), libc::R_OK).map(|()| fd))
        .and_then(fstat);
    let (state, color) = match r {
        Ok(st) if st.st_mode & libc::S_IFMT == libc::S_IFREG => {
            return FileState {
                state: "present",
                color: None,
                size: Some(st.st_size as u64),
            };
        }
        Err(Errno::ENOENT) => ("missing", ansi_grey()),
        Err(e) if errno_is_privilege(e) => ("inaccessible", ansi_highlight_yellow()),
        _ => ("error", ansi_highlight_red()),
    };
    FileState {
        state,
        color: Some(color),
        size: None,
    }
}

string_table! {
    enum CoredumpField {
        Mid = "MESSAGE_ID",
        Pid = "COREDUMP_PID",
        Uid = "COREDUMP_UID",
        Gid = "COREDUMP_GID",
        Sgnl = "COREDUMP_SIGNAL",
        Code = "COREDUMP_CODE",
        Exe = "COREDUMP_EXE",
        Comm = "COREDUMP_COMM",
        Cmdline = "COREDUMP_CMDLINE",
        Hostname = "COREDUMP_HOSTNAME",
        Unit = "COREDUMP_UNIT",
        UserUnit = "COREDUMP_USER_UNIT",
        Session = "COREDUMP_SESSION",
        OwnerUid = "COREDUMP_OWNER_UID",
        Slice = "COREDUMP_SLICE",
        Cgroup = "COREDUMP_CGROUP",
        Timestamp = "COREDUMP_TIMESTAMP",
        Filename = "COREDUMP_FILENAME",
        Truncated = "COREDUMP_TRUNCATED",
        PkgmetaName = "COREDUMP_PACKAGE_NAME",
        PkgmetaVersion = "COREDUMP_PACKAGE_VERSION",
        PkgmetaJson = "COREDUMP_PACKAGE_JSON",
        Tid = "COREDUMP_TID",
        ThreadName = "COREDUMP_THREAD_NAME",
        BootId = "_BOOT_ID",
        MachineId = "_MACHINE_ID",
        Message = "MESSAGE",
    }
}

/// The last value of each field.
#[derive(Default)]
struct Fields([Option<String>; CoredumpField::COUNT]);

impl Fields {
    fn load(j: &mut Journal) -> Self {
        let mut fields = Self::default();
        foreach_data(j, |d| {
            if let Some((i, value)) = CoredumpField::ALL
                .iter()
                .find_map(|i| Some((*i, retrieve(d, i.as_str())?)))
            {
                fields.0[i as usize] = Some(value);
            }
        });
        fields
    }

    fn get(&self, i: CoredumpField) -> Option<&str> {
        self.0[i as usize].as_deref()
    }

    fn is_truncated(&self) -> bool {
        self.get(CoredumpField::Truncated)
            .is_some_and(|t| parse_boolean(t) == Ok(true))
    }
}

fn has_inline_coredump(j: &mut Journal) -> bool {
    sd_journal_get_data(j, "COREDUMP").is_ok()
}

fn print_list(args: &Args, j: &mut Journal, t: &mut Table) -> Result {
    let fields = Fields::load(j);
    let get = |i| fields.get(i);
    let (Some(pid), Some(uid), Some(gid), Some(sgnl), Some(comm)) = (
        get(CoredumpField::Pid),
        get(CoredumpField::Uid),
        get(CoredumpField::Gid),
        get(CoredumpField::Sgnl),
        get(CoredumpField::Comm),
    ) else {
        let na = |i| get(i).unwrap_or("n/a");
        log_warning!(
            "Found a coredump entry without mandatory fields (PID={}, UID={}, GID={}, SIGNAL={}, COMM={}), \
             ignoring.",
            na(CoredumpField::Pid),
            na(CoredumpField::Uid),
            na(CoredumpField::Gid),
            na(CoredumpField::Sgnl),
            na(CoredumpField::Comm)
        );
        return Ok(());
    };

    let ts = sd_journal_get_realtime_usec(j)
        .map_err(|e| log_error_errno!(e, "Failed to get realtime timestamp"))?;
    let normal_coredump = get(CoredumpField::Mid) == Some(SD_MESSAGE_COREDUMP);

    let (mut present, mut color, mut size) = (None, None, u64::MAX);
    if let Some(filename) = get(CoredumpField::Filename) {
        let f = analyze_coredump_file(&resolve_filename(args.root.as_deref(), filename)?);
        (present, color, size) = (Some(f.state), f.color, f.size.unwrap_or(u64::MAX));
    } else if has_inline_coredump(j) {
        present = Some("journal");
    } else if normal_coredump {
        (present, color) = (Some("none"), Some(ansi_grey()));
    }
    if matches!(present, Some("present" | "journal")) && fields.is_truncated() {
        present = Some("truncated");
    }

    let signal = if normal_coredump {
        signal_from_string(sgnl).unwrap_or_else(|e| -(e as i32))
    } else {
        0
    };
    let mut corefile = Cell::opt_string(present);
    if let Some(color) = color {
        corefile = corefile.color(color);
    }
    t.add_many([
        Cell::new(CellData::Timestamp(ts)),
        Cell::new(CellData::Pid(parse_pid(pid).unwrap_or(0))),
        Cell::new(CellData::Uid(parse_uid(uid).unwrap_or(u32::MAX))),
        Cell::new(CellData::Gid(parse_gid(gid).unwrap_or(u32::MAX))),
        Cell::new(CellData::Signal(signal)),
        corefile,
        Cell::string(get(CoredumpField::Exe).unwrap_or(comm)),
        Cell::new(CellData::Size(size)),
    ]);
    Ok(())
}

struct CoredumpFields {
    fields: Fields,
    normal_coredump: bool,
    filename: Option<String>,
    storage: FileState,
    package_json: Option<Value>,
}

impl CoredumpFields {
    fn load(args: &Args, j: &mut Journal) -> Result<Self> {
        sd_journal_set_data_threshold(j, 0);
        let fields = Fields::load(j);

        let mut filename = None;
        let storage = if let Some(f) = fields.get(CoredumpField::Filename) {
            let f = filename.insert(resolve_filename(args.root.as_deref(), f)?);
            let mut storage = analyze_coredump_file(f);
            if storage.state == "present" && fields.is_truncated() {
                storage.state = "truncated";
            }
            storage
        } else {
            let state = if has_inline_coredump(j) {
                "journal"
            } else {
                "none"
            };
            FileState {
                state,
                color: None,
                size: None,
            }
        };

        let package_json = fields.get(CoredumpField::PkgmetaJson).and_then(|p| {
            json::parse(p, ParseFlags::MUST_BE_OBJECT)
                .map_err(|e| {
                    let esc = cescape(p);
                    log_warning_errno!(
                        e.errno,
                        "Failed to parse COREDUMP_PACKAGE_JSON \"{esc}\", ignoring"
                    )
                })
                .ok()
        });
        Ok(Self {
            normal_coredump: fields.get(CoredumpField::Mid) == Some(SD_MESSAGE_COREDUMP),
            fields,
            filename,
            storage,
            package_json,
        })
    }
}

/// `VALUE (NAME)`, or only the value if it is no ID.
fn with_name(value: &str, name: Result<String>) -> String {
    name.map_or_else(|_| value.to_owned(), |name| format!("{value} ({name})"))
}

fn print_info(args: &Args, file: &mut dyn Write, j: &mut Journal, need_space: bool) -> Result {
    let f = CoredumpFields::load(args, j)?;
    let get = |i| f.fields.get(i);
    let (highlight, normal) = (ansi_highlight(), ansi_normal());

    if need_space {
        let _ = writeln!(file);
    }
    let mut line = |name: &str, value: &str| {
        let _ = writeln!(file, "{name:>14}: {value}");
    };
    let in_parentheses = |s: Option<&str>| s.map_or(String::new(), |s| format!(" ({s})"));

    let pid = get(CoredumpField::Pid).unwrap_or("n/a");
    line(
        "PID",
        &format!(
            "{highlight}{pid}{normal}{}",
            in_parentheses(get(CoredumpField::Comm))
        ),
    );
    if let Some(tid) = get(CoredumpField::Tid) {
        line(
            "TID",
            &format!("{tid}{}", in_parentheses(get(CoredumpField::ThreadName))),
        );
    }
    if let Some(uid) = get(CoredumpField::Uid) {
        line("UID", &with_name(uid, parse_uid(uid).map(uid_to_name)));
    }
    if let Some(gid) = get(CoredumpField::Gid) {
        line("GID", &with_name(gid, parse_gid(gid).map(gid_to_name)));
    }

    if let Some(sgnl) = get(CoredumpField::Sgnl) {
        // With --backtrace this is whatever the reporter considers to be the reason.
        let name = if f.normal_coredump {
            "Signal"
        } else {
            "Reason"
        };
        match safe_atoi(sgnl) {
            Ok(sig) if f.normal_coredump => {
                let mut s = format!("{sgnl} ({})", signal_to_string(sig));
                if let Some(code) = get(CoredumpField::Code) {
                    s += " si_code: ";
                    s += safe_atoi(code)
                        .ok()
                        .and_then(|n| signal_code_to_string(sig, n))
                        .unwrap_or(code);
                }
                line(name, &s);
            }
            _ => line(name, sgnl),
        }
    }

    if let Some(timestamp) = get(CoredumpField::Timestamp) {
        let null = || "(null)".to_owned();
        match safe_atou64(timestamp) {
            Ok(u) => line(
                "Timestamp",
                &format!(
                    "{} ({})",
                    format_timestamp(u).unwrap_or_else(null),
                    format_timestamp_relative(u).unwrap_or_else(null)
                ),
            ),
            Err(_) => line("Timestamp", timestamp),
        }
    }
    if let Some(cmdline) = get(CoredumpField::Cmdline) {
        line("Command Line", cmdline);
    }
    if let Some(exe) = get(CoredumpField::Exe) {
        line("Executable", &format!("{highlight}{exe}{normal}"));
    }
    for (name, field) in [
        ("Control Group", CoredumpField::Cgroup),
        ("Unit", CoredumpField::Unit),
        ("User Unit", CoredumpField::UserUnit),
        ("Slice", CoredumpField::Slice),
        ("Session", CoredumpField::Session),
    ] {
        if let Some(value) = get(field) {
            line(name, value);
        }
    }
    if let Some(uid) = get(CoredumpField::OwnerUid) {
        line(
            "Owner UID",
            &with_name(uid, parse_uid(uid).map(uid_to_name)),
        );
    }
    for (name, field) in [
        ("Boot ID", CoredumpField::BootId),
        ("Machine ID", CoredumpField::MachineId),
        ("Hostname", CoredumpField::Hostname),
    ] {
        if let Some(value) = get(field) {
            line(name, value);
        }
    }

    if let Some(filename) = &f.filename {
        let color = f.storage.color.unwrap_or_default();
        line(
            "Storage",
            &format!("{color}{filename} ({}){normal}", f.storage.state),
        );
        if let Some(size) = f.storage.size {
            line("Size on Disk", &format_bytes(size));
        }
    } else {
        line("Storage", f.storage.state);
    }

    if let (Some(name), Some(version)) = (
        get(CoredumpField::PkgmetaName),
        get(CoredumpField::PkgmetaVersion),
    ) {
        line("Package", &format!("{name}/{version}"));
    }
    // Of the main module only.
    let modules = f.package_json.as_ref().and_then(Value::as_object);
    if let (Some(exe), Some(modules)) = (get(CoredumpField::Exe), modules)
        && let Some((_, module)) = modules
            .iter()
            .find(|(name, _)| path_equal_filename(name, exe))
        && let Some(build_id) = module.get("buildId")
    {
        line("build-id", build_id.as_str().unwrap_or("(null)"));
    }

    if let Some(message) = get(CoredumpField::Message) {
        line(
            "Message",
            strstrip(&message.replace('\n', "\n                ")),
        );
    }
    Ok(())
}

fn print_info_json(args: &Args, file: &mut dyn Write, j: &mut Journal) -> Result {
    let f = CoredumpFields::load(args, j)?;
    let get = |i| f.fields.get(i);
    // A number if it is one, else the string as it is.
    let or_string = |field: CoredumpField, number: Option<Value>| {
        number.or_else(|| get(field).map(Value::from))
    };
    let parsed = |field: CoredumpField, parse: fn(&str) -> Option<Value>| {
        or_string(field, get(field).and_then(parse))
    };
    let pid = |s: &str| parse_pid(s).ok().map(Value::from);
    let uid = |s: &str| parse_uid(s).ok().map(Value::from);

    let mut b = Builder::new();
    let mut add = |name: &str, value: Option<Value>| {
        if let Some(value) = value {
            b = std::mem::take(&mut b).pair(name, value);
        }
    };
    let string = |field| get(field).map(Value::from);

    add("PID", parsed(CoredumpField::Pid, pid));
    add("TID", parsed(CoredumpField::Tid, pid));
    add("ThreadName", string(CoredumpField::ThreadName));
    add("UID", parsed(CoredumpField::Uid, uid));
    add(
        "GID",
        parsed(CoredumpField::Gid, |s| parse_gid(s).ok().map(Value::from)),
    );
    if f.normal_coredump {
        let signal = get(CoredumpField::Sgnl)
            .and_then(|s| safe_atoi(s).ok())
            .filter(|s| *s > 0);
        add(
            "Signal",
            or_string(CoredumpField::Sgnl, signal.map(Value::from)),
        );
        add("SignalName", signal.map(|s| signal_to_string(s).into()));
        add(
            "SignalCode",
            parsed(CoredumpField::Code, |s| safe_atoi(s).ok().map(Value::from)),
        );
    } else {
        add("Reason", string(CoredumpField::Sgnl));
    }
    add(
        "Timestamp",
        parsed(CoredumpField::Timestamp, |s| {
            safe_atou64(s)
                .ok()
                .filter(|t| *t != USEC_INFINITY)
                .map(Value::from)
        }),
    );
    for (name, field) in [
        ("Executable", CoredumpField::Exe),
        ("Command", CoredumpField::Comm),
        ("CommandLine", CoredumpField::Cmdline),
        ("ControlGroup", CoredumpField::Cgroup),
        ("Unit", CoredumpField::Unit),
        ("UserUnit", CoredumpField::UserUnit),
        ("Slice", CoredumpField::Slice),
        ("Session", CoredumpField::Session),
    ] {
        add(name, string(field));
    }
    add("OwnerUID", parsed(CoredumpField::OwnerUid, uid));
    add("BootID", string(CoredumpField::BootId));
    add("MachineID", string(CoredumpField::MachineId));
    add("Hostname", string(CoredumpField::Hostname));
    add("Storage", Some(f.storage.state.into()));
    add("Filename", f.filename.as_deref().map(Value::from));
    add("DiskSize", f.storage.size.map(Value::from));
    add("PackageName", string(CoredumpField::PkgmetaName));
    add("PackageVersion", string(CoredumpField::PkgmetaVersion));
    add("Package", f.package_json.clone());
    add("Message", string(CoredumpField::Message));

    let mut file = file;
    dump(Some(&b.build()), args.json_format_flags, &mut file)
        .map_err(|e| log_error_errno!(e, "Failed to dump JSON object"))
}

pub fn print_entry(
    args: &Args,
    f: &mut dyn Write,
    j: &mut Journal,
    need_space: bool,
    table: Option<&mut Table>,
) -> Result {
    if let Some(table) = table {
        return print_list(args, j, table);
    }
    if let Some(field) = &args.field {
        print_field(f, j, field);
        return Ok(());
    }
    if args.json_format_flags.enabled() {
        return print_info_json(args, f, j);
    }
    print_info(args, f, j, need_space)
}
