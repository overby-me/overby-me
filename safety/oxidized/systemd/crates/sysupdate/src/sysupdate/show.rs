//! `list` and `check-new`

use sd_basic::glyph_util::glyph_check_mark_space;
use sd_basic::hexdecoct::hexmem;
use sd_basic::string_util::yes_no;
use sd_basic::strv::strv_uniq;
use sd_basic::time::USEC_INFINITY;
use sd_basic::{Errno, Result, log_debug};
use sd_shared::ansi_color::{
    ansi_highlight, ansi_highlight_red, ansi_highlight_yellow, ansi_normal,
};
use sd_shared::format_table::{Cell, CellData, Table, TableErsatz};
use sd_shared::log_error_synthetic;
use sd_shared::pager::pager_open;
use sd_shared::pretty_print::terminal_urlify;
use sd_varlink::json::{Builder, FormatFlags};

use crate::sysupdate_instance::Instance;
use crate::sysupdate_resource::ResourceType;
use crate::sysupdate_update_set::UpdateSet;
use crate::sysupdate_update_set_flags::{
    UpdateSetFlags as F, update_set_flags_to_color, update_set_flags_to_glyph,
    update_set_flags_to_string,
};

use super::cmdline::{Arguments, context_from_cmdline, dump_json, refuse_selection};
use super::context::{Context, ReadDefinitionsFlags, context_load_online};
use super::update_sets::context_update_set_by_version;

fn context_show_table(c: &Context, args: &Arguments) -> Result {
    let mut t = Table::new(&["", "version", "installed", "available", "assessment"]);
    t.set_align_percent(0, 100);
    t.set_align_percent(2, 50);
    t.set_align_percent(3, 50);
    for us in &c.update_sets {
        let color = update_set_flags_to_color(us.flags);
        let mark = |flag| glyph_check_mark_space(us.flags.contains(flag));
        let cells = [
            update_set_flags_to_glyph(us.flags),
            &us.version,
            mark(F::INSTALLED),
            mark(F::AVAILABLE),
            update_set_flags_to_string(us.flags, &us.version)?,
        ];
        t.add_many(cells.map(|s| {
            let cell = Cell::string(s);
            match color {
                Some(color) => cell.color(color),
                None => cell,
            }
        }));
    }
    t.print_with_pager(args.json_format_flags, args.pager_flags, args.legend)
}

/// Columns of the table of instances from this one on are shown only if there is something in them.
const FIRST_OPTIONAL_COLUMN: usize = 2;

fn instance_cells(i: &Instance) -> [Option<CellData>; 11] {
    let m = &i.metadata;
    let known = |v: u64| Some(v).filter(|v| *v != u64::MAX);
    [
        m.partition_uuid.map(CellData::Uuid),
        m.partition_flags.map(CellData::Uint64Hex),
        Some(m.mtime)
            .filter(|t| *t != USEC_INFINITY)
            .map(CellData::Timestamp),
        m.mode.map(CellData::Mode),
        known(m.size).map(CellData::Size),
        known(m.tries_done).map(CellData::Uint),
        known(m.tries_left).map(CellData::Uint),
        m.no_auto.map(CellData::Boolean),
        m.read_only.map(CellData::Boolean),
        m.growfs.map(CellData::Boolean),
        m.sha256sum.map(|h| CellData::String(hexmem(h))),
    ]
}

fn instances_table(c: &Context, us: &UpdateSet) -> Table {
    let mut t = Table::new(&[
        "type",
        "path",
        "ptuuid",
        "ptflags",
        "mtime",
        "mode",
        "size",
        "tries-done",
        "tries-left",
        "noauto",
        "ro",
        "growfs",
        "sha256",
    ]);
    for column in 3..=8 {
        t.set_align_percent(column, 100);
    }
    t.set_ersatz_string(TableErsatz::Dash);
    // Else there would be underscores in these names, which was not so before v257.
    t.set_json_field_name(7, "tries-done");
    t.set_json_field_name(8, "tries-left");

    let mut have = [false; 11];
    for i in us.instances.iter().flatten() {
        t.add(Cell::string(i.resource_type.as_str()));
        t.add(Cell::path(i.path.as_str()));
        for (have, data) in have.iter_mut().zip(instance_cells(i)) {
            *have |= data.is_some();
            t.add(data.map_or_else(Cell::empty, Cell::new));
        }
    }

    // Whether the target makes use of the attributes matters as well.
    let has_target =
        |f: fn(ResourceType) -> bool| c.transfers.iter().any(|t| f(t.target.resource_type));
    let partition = has_target(|t| t == ResourceType::Partition);
    let filesystem = has_target(ResourceType::is_filesystem);
    // Some columns are shown or hidden together.
    for (columns, relevant) in [
        (2..=3, partition),
        (4..=5, filesystem),
        (6..=6, true),
        (7..=8, true),
        (9..=9, true),
        (10..=10, true),
        (11..=11, true),
        (12..=12, true),
    ] {
        let columns: Vec<usize> = columns.collect();
        let have = columns.iter().any(|n| have[n - FIRST_OPTIONAL_COLUMN]);
        if !relevant || !have {
            t.hide_column_from_display(&columns);
        }
    }
    t
}

fn context_show_version(c: &Context, args: &Arguments, version: &str) -> Result {
    let Some(us) = context_update_set_by_version(c, version).map(|n| &c.update_sets[n]) else {
        return Err(log_error_synthetic!(
            Errno::ENOENT,
            "Update '{version}' not found."
        ));
    };
    if args
        .json_format_flags
        .intersects(FormatFlags::OFF | FormatFlags::PRETTY | FormatFlags::PRETTY_AUTO)
    {
        pager_open(args.pager_flags);
    }

    let mut changelog_urls: Vec<String> = c
        .transfers
        .iter()
        .flat_map(|t| &t.changelog)
        .map(|url| url.replace("@v", version))
        .collect();
    strv_uniq(&mut changelog_urls);
    let mut t = instances_table(c, us);
    let flags = us.flags;

    if args.json_format_flags.enabled() {
        return dump_json(
            args,
            &Builder::new()
                .string("version", us.version.as_str())
                .boolean("newest", flags.contains(F::NEWEST))
                .boolean("available", flags.contains(F::AVAILABLE))
                .boolean("installed", flags.contains(F::INSTALLED))
                .boolean("partial", flags.contains(F::PARTIAL))
                .boolean("pending", flags.contains(F::PENDING))
                .boolean("obsolete", flags.contains(F::OBSOLETE))
                .boolean("protected", flags.contains(F::PROTECTED))
                .boolean("incomplete", flags.contains(F::INCOMPLETE))
                .strv("changelogUrls", &changelog_urls)
                .pair("contents", t.to_json())
                .build(),
        );
    }

    let state = update_set_flags_to_string(flags, &us.version)?;
    let color = update_set_flags_to_color(flags).unwrap_or_default();
    let normal = ansi_normal();
    let when = |condition: bool, s: &'static str| if condition { s } else { "" };
    let incomplete = flags.contains(F::INCOMPLETE);
    let is_protected = flags.contains(F::INSTALLED | F::PROTECTED);
    let obsolete = flags.contains(F::OBSOLETE);
    println!(
        "{color}{}{normal} Version: {}",
        update_set_flags_to_glyph(flags),
        us.version
    );
    println!("    State: {color}{state}{normal}");
    println!(
        "Installed: {}{}{}{}{normal}{}{}",
        yes_no(flags.contains(F::INSTALLED)),
        when(flags.contains(F::INSTALLED | F::NEWEST), " (newest)"),
        when(incomplete, ansi_highlight_yellow()),
        when(incomplete, " (incomplete)"),
        when(flags.contains(F::INSTALLED | F::PENDING), " (pending)"),
        when(flags.contains(F::INSTALLED | F::PARTIAL), " (partial)"),
    );
    println!(
        "Available: {}{}",
        yes_no(flags.contains(F::AVAILABLE)),
        when(
            flags & (F::INSTALLED | F::AVAILABLE | F::NEWEST) == F::AVAILABLE | F::NEWEST,
            " (newest)"
        )
    );
    println!(
        "Protected: {}{}{normal}",
        when(is_protected, ansi_highlight()),
        yes_no(is_protected)
    );
    println!(
        " Obsolete: {}{}{normal}",
        when(obsolete, ansi_highlight_red()),
        yes_no(obsolete)
    );
    for url in &changelog_urls {
        println!("ChangeLog: {}", terminal_urlify(url, url));
    }
    println!();
    t.print_with_pager(args.json_format_flags, args.pager_flags, args.legend)
}

const REQUIRES_ENABLED: ReadDefinitionsFlags = ReadDefinitionsFlags::REQUIRES_ENABLED_TRANSFERS
    .union(ReadDefinitionsFlags::REQUIRES_ANY_TRANSFERS);

pub(super) fn verb_list(argv: &[String], _: usize, args: &mut Arguments) -> Result<i32> {
    let mut c = context_from_cmdline(args);
    refuse_selection(&c, &argv[0], false)?;
    context_load_online(&mut c, true, REQUIRES_ENABLED)?;

    if let Some(version) = argv.get(1) {
        return context_show_version(&c, args, version).map(|()| 0);
    }
    if !args.json_format_flags.enabled() {
        return context_show_table(&c, args).map(|()| 0);
    }

    let current = c
        .update_sets
        .iter()
        .rfind(|us| us.flags.contains(F::INSTALLED | F::NEWEST));
    let name = if current.is_some_and(|us| us.flags.contains(F::PENDING)) {
        "current+pending"
    } else {
        "current"
    };
    let mut appstream_urls: Vec<String> = c
        .transfers
        .iter()
        .flat_map(|t| &t.appstream)
        .cloned()
        .collect();
    strv_uniq(&mut appstream_urls);
    dump_json(
        args,
        &Builder::new()
            .string(name, current.map(|us| us.version.as_str()))
            .strv("all", c.update_sets.iter().map(|us| &us.version))
            .strv("appstreamUrls", &appstream_urls)
            .build(),
    )
    .map(|()| 0)
}

pub(super) fn verb_check_new(argv: &[String], _: usize, args: &mut Arguments) -> Result<i32> {
    let mut c = context_from_cmdline(args);
    refuse_selection(&c, &argv[0], false)?;
    context_load_online(&mut c, true, REQUIRES_ENABLED)?;

    let candidate = c.candidate.map(|n| c.update_sets[n].version.as_str());
    if args.json_format_flags.enabled() {
        let v = Builder::new().string("available", candidate).build();
        dump_json(args, &v)?;
    } else {
        match candidate {
            Some(version) => println!("{version}"),
            None => log_debug!("No candidate found."),
        }
    }
    Ok(i32::from(candidate.is_none()))
}
