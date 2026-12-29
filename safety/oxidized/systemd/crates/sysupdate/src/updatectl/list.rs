//! `list` and `check`

use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::string_util::empty_to_dash;
use sd_basic::{Errno, Result, log_error_errno, log_info};
use sd_bus::Message;
use sd_bus_shared::bus_util::bus_log_parse_error;
use sd_shared::ansi_color::ansi_normal;
use sd_shared::format_table::{Cell, CellData, Table};
use sd_shared::pretty_print::{terminal_urlify, urlify_enabled};
use sd_varlink::dispatch_table;
use sd_varlink::json::{self, DispatchField, DispatchFlags, Kind, ParseFlags, Value, VariantType};

use crate::sysupdate_update_set_flags::{
    UpdateSetFlags as F, update_set_flags_to_color, update_set_flags_to_glyph,
    update_set_flags_to_string,
};

use super::client::{Client, Next, Operation};
use super::{
    Arguments, call_target, ensure_targets, get_current_version, get_target_path_property,
    log_bad_targets, log_bus_error, log_no_targets, parse_target, parse_targets,
};

fn list_targets(args: &Arguments) -> Result {
    let bus = args.bus()?;
    let targets = ensure_targets(&bus, &[]).map_err(log_no_targets)?;
    let parsed = parse_targets(&targets, false).map_err(log_bad_targets)?;

    let mut t = Table::new(&["target", "version", "path"]);
    for (target, (target_path, _)) in targets.iter().zip(&parsed) {
        let version = get_current_version(&bus, target_path, target)?;
        let path = get_target_path_property(&bus, target_path, target)?;
        t.add_many([
            Cell::string(target.as_str()),
            Cell::string(empty_to_dash(Some(&version))),
            Cell::string(path),
        ]);
    }
    args.print_table(&mut t)
}

/// The reply to Describe().
#[derive(Default)]
struct Version {
    version: Option<String>,
    newest: bool,
    available: bool,
    installed: bool,
    partial: bool,
    pending: bool,
    obsolete: bool,
    protected: bool,
    incomplete: bool,
    changelog: Vec<String>,
    contents: Value,
}

impl Version {
    fn version(&self) -> &str {
        self.version.as_deref().unwrap_or_default()
    }

    fn flags(&self) -> F {
        [
            (self.newest, F::NEWEST),
            (self.available, F::AVAILABLE),
            (self.installed, F::INSTALLED),
            (self.partial, F::PARTIAL),
            (self.pending, F::PENDING),
            (self.obsolete, F::OBSOLETE),
            (self.protected, F::PROTECTED),
            (self.incomplete, F::INCOMPLETE),
        ]
        .into_iter()
        .filter_map(|(set, flag)| set.then_some(flag))
        .collect()
    }

    /// What marks text as a link to the changelog. The text itself is not one if terminals cannot have links.
    fn link_mark(&self) -> &'static str {
        if urlify_enabled() && !self.changelog.is_empty() {
            glyph(Glyph::ExternalLink)
        } else {
            ""
        }
    }

    /// Links to the first changelog.
    fn linked_cell(&self, text: String) -> Cell {
        let cell = Cell::string(text);
        match self.changelog.first() {
            Some(url) => cell.url(url.as_str()),
            None => cell,
        }
    }
}

fn dispatch_contents(_: &str, v: &Value, _: DispatchFlags, contents: &mut Value) -> Result {
    *contents = v.clone();
    Ok(())
}

fn parse_describe(reply: &Message) -> Result<Version> {
    const TABLE: &[DispatchField<Version>] = dispatch_table! { Version;
        "version", VariantType::String, json::dispatch_version, version, 0;
        "newest", VariantType::Boolean, json::dispatch_bool, newest, 0;
        "available", VariantType::Boolean, json::dispatch_bool, available, 0;
        "installed", VariantType::Boolean, json::dispatch_bool, installed, 0;
        "partial", VariantType::Boolean, json::dispatch_bool, partial, 0;
        "pending", VariantType::Boolean, json::dispatch_bool, pending, 0;
        "obsolete", VariantType::Boolean, json::dispatch_bool, obsolete, 0;
        "protected", VariantType::Boolean, json::dispatch_bool, protected, 0;
        "incomplete", VariantType::Boolean, json::dispatch_bool, incomplete, 0;
        "changelogUrls", VariantType::Array, json::dispatch_strv, changelog, 0;
        "contents", VariantType::Array, dispatch_contents, contents, 0;
    };
    let text: &str = reply.read().map_err(bus_log_parse_error)?;
    let v = json::parse(text, ParseFlags::empty())
        .map_err(|e| log_error_errno!(e.errno, "Failed to parse JSON"))?;
    let mut version = Version::default();
    json::dispatch(&v, TABLE, DispatchFlags::ALLOW_EXTENSIONS, &mut version)
        .map_err(|e| log_error_errno!(e.errno, "Failed to parse JSON"))?;
    Ok(version)
}

fn list_versions_finished(c: &mut Client, _: usize, reply: &Message) -> Result<Next> {
    if let Some(e) = reply.error() {
        return Err(log_bus_error(e, None, "call Describe"));
    }
    let v = parse_describe(reply)
        .map_err(|e| log_error_errno!(e, "Failed to parse Describe output"))?;

    let flags = v.flags();
    let cells = [
        Cell::string(update_set_flags_to_glyph(flags)),
        v.linked_cell(format!("{}{}", v.version(), v.link_mark())),
        Cell::string(update_set_flags_to_string(flags, v.version())?),
    ];
    let color = update_set_flags_to_color(flags);
    c.table.add_many(cells.map(|cell| match color {
        Some(color) => cell.color(color),
        None => cell,
    }));
    Ok(Next::Finished)
}

fn list_versions(args: &Arguments, target_path: &str) -> Result {
    let bus = args.bus()?;
    let reply = call_target(&bus, target_path, "List", &(args.flags(),))
        .map_err(|e| log_bus_error(&e, None, "call List"))?;
    let versions: Vec<String> = reply.read().map_err(bus_log_parse_error)?;

    let mut t = Table::new(&["", "version", "status"]);
    t.set_sort(&[1]);
    t.set_reverse(1, true);
    let mut c = Client::new(args, t)?;
    for version in &versions {
        let id = c.add(Operation::new(target_path, ""));
        c.call(
            id,
            "Describe",
            &(version, args.flags()),
            list_versions_finished,
        )
        .map_err(|e| log_error_errno!(e, "Failed to call Describe"))?;
    }
    c.run()?;
    args.print_table(&mut c.table)
}

fn content_cell(key: &str, value: &Value) -> Result<Cell> {
    let number = || json::unsigned(value).ok_or(Errno::EINVAL);
    let small = |n: u64| u32::try_from(n).map_err(|_e| Errno::ERANGE);
    Ok(match (key, value.kind()) {
        (_, Kind::Null) => Cell::empty(),
        ("ptflags", _) => Cell::new(CellData::Uint64Hex(number()?)),
        ("size", _) => Cell::new(CellData::Size(number()?)),
        ("mode", _) => Cell::new(CellData::Mode(small(number()?)?)),
        ("mtime", _) => Cell::new(CellData::Timestamp(number()?)),
        (_, Kind::String(s)) => Cell::string(s.as_str()),
        (_, Kind::Bool(b)) => Cell::boolean(*b),
        _ => Cell::uint(number()?),
    })
}

fn describe(args: &Arguments, target_path: &str, version: &str) -> Result {
    let bus = args.bus()?;
    let reply = call_target(&bus, target_path, "Describe", &(version, args.flags()))
        .map_err(|e| log_bus_error(&e, None, "call Describe"))?;
    let v = parse_describe(&reply)
        .map_err(|e| log_error_errno!(e, "Failed to parse Describe output"))?;

    let flags = v.flags();
    let state = update_set_flags_to_string(flags, v.version())?;
    let color = update_set_flags_to_color(flags).unwrap_or_default();
    let normal = ansi_normal();
    println!(
        "{color}{}{normal} Version: {}",
        update_set_flags_to_glyph(flags),
        v.version()
    );
    println!("    State: {color}{state}{normal}");
    for url in &v.changelog {
        println!("ChangeLog: {}", terminal_urlify(url, url));
    }
    println!();

    // The columns are those of the first entry, like all that follow.
    let entries: Vec<_> = v
        .contents
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .collect();
    let mut t = Table::new_raw(entries.first().map_or(1, |entry| entry.len()));
    if let Some(entry) = entries.first() {
        for key in entry.keys() {
            t.add(Cell::new(CellData::Header(key.clone())).uppercase());
        }
    }
    for entry in &entries {
        for (key, value) in *entry {
            let cell = content_cell(key, value)
                .map_err(|e| log_error_errno!(e, "Failed to parse JSON"))?;
            t.add(cell);
        }
    }
    args.print_table(&mut t)
}

pub(super) fn verb_list(argv: &[String], _: usize, args: &mut Arguments) -> Result<i32> {
    match argv.get(1).map(|target| parse_target(target)) {
        None => list_targets(args),
        Some((target_path, Some(version))) => describe(args, &target_path, version),
        Some((target_path, None)) => list_versions(args, &target_path),
    }
    .map(|()| 0)
}

fn check_describe_finished(c: &mut Client, id: usize, reply: &Message) -> Result<Next> {
    if let Some(e) = reply.error() {
        return Err(log_bus_error(e, None, "call Describe"));
    }
    let v = parse_describe(reply)
        .map_err(|e| log_error_errno!(e, "Failed to parse output of Describe"))?;

    let bus = c.bus.clone();
    let o = c.operation(id)?;
    let current = get_current_version(&bus, &o.target_path, &o.target_id)?;
    let target_id = o.target_id.clone();
    let update = format!(
        "{} {} {}{}",
        empty_to_dash(Some(&current)),
        glyph(Glyph::ArrowRight),
        v.version(),
        v.link_mark()
    );
    c.table
        .add_many([Cell::string(target_id), v.linked_cell(update)]);
    Ok(Next::Finished)
}

fn check_finished(c: &mut Client, id: usize, reply: &Message) -> Result<Next> {
    if let Some(e) = reply.error() {
        let target_id = c.operation(id)?.target_id.clone();
        return Err(log_bus_error(e, Some(&target_id), "call CheckNew"));
    }
    let new_version: &str = reply.read().map_err(bus_log_parse_error)?;
    if new_version.is_empty() {
        return Ok(Next::Finished);
    }
    let flags = c.flags;
    c.call(
        id,
        "Describe",
        &(new_version, flags),
        check_describe_finished,
    )
    .map_err(|e| log_error_errno!(e, "Failed to call Describe"))?;
    Ok(Next::Continue)
}

pub(super) fn verb_check(argv: &[String], _: usize, args: &mut Arguments) -> Result<i32> {
    let targets = ensure_targets(&args.bus()?, &argv[1..]).map_err(log_no_targets)?;
    let parsed = parse_targets(&targets, false).map_err(log_bad_targets)?;

    let mut t = Table::new(&["target", "update"]);
    t.set_sort(&[0]);
    let mut c = Client::new(args, t)?;
    for (target, (target_path, _)) in targets.iter().zip(&parsed) {
        let id = c.add(Operation::new(target_path, target));
        c.call(id, "CheckNew", &(), check_finished)
            .map_err(|e| log_error_errno!(e, "Failed to call CheckNew for target {target}"))?;
    }
    c.run()?;

    if c.table.is_empty() {
        log_info!("No updates available.");
        return Ok(0);
    }
    args.print_table(&mut c.table).map(|()| 0)
}
