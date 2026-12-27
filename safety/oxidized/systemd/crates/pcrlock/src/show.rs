//! What is in the event log, as tables and as JSON.

use std::io::stdout;

use sd_basic::ansi_color::{ansi_grey, ansi_highlight_green_red, ansi_highlight_red, ansi_normal};
use sd_basic::color_util::hsv_to_rgb;
use sd_basic::glyph_util::{Glyph, emoji_enabled, glyph, glyph_check_mark};
use sd_basic::hexdecoct::hexmem;
use sd_basic::memory_util::memeqbyte;
use sd_basic::{Result, log_error_errno};
use sd_shared::format_table::{Cell, CellData, Table, TableErsatz};
use sd_shared::pager::pager_open;
use sd_tpm2::tpm2_event_log::tpm2_log_event_type_to_string;
use sd_tpm2::tpm2_util::{TPM2_PCRS_MAX, tpm2_hash_alg_to_string, tpm2_pcr_index_to_string};
use sd_varlink::json::{self, Builder, FormatFlags, Value};

use crate::Args;
use crate::event_log::{
    EventLog, EventLogRecord, EventPayloadValid, MeasuredInto, event_log_load_and_process,
    event_log_load_and_process_components,
};

/// A color for each PCR that is neither reddish nor greenish, since these have a meaning.
/// See <https://en.wikipedia.org/wiki/Hue>.
fn map_pcr_to_hue(pcr: u32) -> f64 {
    const EXCLUDE_RED_RANGE: f64 = 60.0;
    const EXCLUDE_GREEN_RANGE: f64 = 60.0;
    let step = (360.0 - EXCLUDE_RED_RANGE - EXCLUDE_GREEN_RANGE) / f64::from(TPM2_PCRS_MAX - 1);
    let mut h = step * f64::from(pcr) + EXCLUDE_RED_RANGE / 2.0;
    if h > 120.0 - EXCLUDE_GREEN_RANGE / 2.0 {
        h += EXCLUDE_GREEN_RANGE;
    }
    h.min(360.0 - EXCLUDE_RED_RANGE / 2.0)
}

fn color_for_pcr(pcr: u32) -> String {
    let (r, g, b) = hsv_to_rgb(map_pcr_to_hue(pcr), 100.0, 90.0);
    format!("\x1b[38;2;{r};{g};{b}m")
}

fn header(s: impl Into<String>) -> Cell {
    Cell::new(CellData::Header(s.into())).uppercase()
}

#[expect(
    clippy::expect_used,
    reason = "an event log has only the algorithms of TPM2_HASH_ALGORITHMS, which all have a name"
)]
pub fn algorithm_name(algorithm: u16) -> &'static str {
    tpm2_hash_alg_to_string(algorithm).expect("a known hash algorithm")
}

/// A column per algorithm, of which without JSON only the primary one is shown. `prefix` is that of the header and of
/// the name in JSON.
fn add_algorithm_columns(
    args: &Args,
    el: &EventLog,
    table: &mut Table,
    first_column: usize,
    prefix: Option<(&str, &str)>,
) {
    for (column, algorithm) in (first_column..).zip(&el.algorithms) {
        let name = algorithm_name(*algorithm);
        let (title, json_name) = match prefix {
            Some((title, field)) => (
                format!("{title} {name}"),
                format!("{field}{}", name.to_ascii_uppercase()),
            ),
            None => (name.to_owned(), name.to_owned()),
        };
        table.add(header(title));
        if !args.json_format_flags.enabled()
            && el.primary_algorithm.is_some_and(|p| p != *algorithm)
        {
            table.hide_column_from_display(&[column]);
        }
        table.set_json_field_name(column, &json_name);
    }
}

fn hash_text(args: &Args, hash: &[u8]) -> String {
    let mut hex = hexmem(hash);
    if !args.json_format_flags.enabled() {
        hex.truncate(args.abbreviate_hash);
    }
    hex
}

fn log_table_row(args: &Args, el: &EventLog, record: &EventLogRecord, table: &mut Table) {
    match record.register {
        MeasuredInto::Pcr(pcr) => table.add_many([
            Cell::uint(pcr),
            Cell::string(glyph(Glyph::FullBlock)).color_string(color_for_pcr(pcr)),
            Cell::opt_string(tpm2_pcr_index_to_string(pcr)),
        ]),
        MeasuredInto::NvIndex(nv_index) => {
            table.add_many([
                Cell::new(CellData::Uint32Hex0x(nv_index)),
                Cell::empty(),
                Cell::empty(),
            ]);
        }
    }

    let (origin, event) = match (&record.firmware, record.userspace_event_type) {
        (Some(f), _) => (
            Some("F"),
            tpm2_log_event_type_to_string(f.event_type).map_or_else(
                || Cell::new(CellData::Uint32Hex(f.event_type)),
                Cell::string,
            ),
        ),
        (None, Some(t)) => (Some("U"), Cell::string(t.as_str())),
        (None, None) => (None, Cell::empty()),
    };
    table.add(event);
    table.add(match record.event_payload_valid {
        None | Some(EventPayloadValid::DontKnow) => Cell::empty(),
        Some(v) => {
            let valid = v == EventPayloadValid::Yes;
            Cell::new(CellData::BooleanCheckmark(valid)).color(ansi_highlight_green_red(valid))
        }
    });
    for algorithm in &el.algorithms {
        table.add(Cell::opt_string(
            record
                .find_bank(*algorithm)
                .map(|b| hash_text(args, &b.hash)),
        ));
    }

    let basename = |s: Option<&str>| {
        s.map_or_else(Cell::empty, |s| Cell::new(CellData::PathBasename(s.into())))
    };
    table.add_many([
        Cell::opt_string(origin),
        basename(record.source.as_deref()),
        basename(record.mapped.first().map(|c| el.components[*c].id.as_str())),
        Cell::opt_string(record.description.as_deref()),
    ]);
}

fn log_table(args: &Args, el: &EventLog) -> Table {
    let phase_column = 5 + el.algorithms.len();
    let mut table = Table::new_raw(phase_column + 4);
    table.set_ersatz_string(TableErsatz::Dash);
    table.add_many([
        header("pcr").align_percent(100),
        header(""),
        header("pcrname"),
        header("event"),
        header("match").align_percent(100),
    ]);
    add_algorithm_columns(args, el, &mut table, 5, None);
    table.add_many(["F/U", "source", "component", "description"].map(header));
    // The source, and in JSON the block of color
    table.hide_column_from_display(&[phase_column + 1]);
    if args.json_format_flags.enabled() {
        table.hide_column_from_display(&[1]);
    }
    table.set_json_field_name(phase_column, "phase");

    for record in &el.records {
        if args.pcr_mask != 0
            && record
                .pcr()
                .is_some_and(|pcr| args.pcr_mask & 1 << pcr == 0)
        {
            continue;
        }
        log_table_row(args, el, record, &mut table);
    }
    table
}

fn is_unset_pcr(value: &[u8]) -> bool {
    memeqbyte(0, value) || memeqbyte(0xff, value)
}

fn pcr_table_row(args: &Args, el: &EventLog, pcr: u32, table: &mut Table) {
    let register = &el.registers[pcr as usize];
    let hash_match = register.checks_out();
    let fully_recognized = register.fully_recognized;
    let seen = register.n_measurements > 0;
    let missing_components = el.missing_component_pcrs & 1 << pcr != 0;
    let has_components = el.has_component_pcrs & 1 << pcr != 0;

    let emoji = if !seen && !has_components {
        ""
    } else if !hash_match {
        glyph(Glyph::DepressedSmiley)
    } else if !fully_recognized {
        glyph(Glyph::UnhappySmiley)
    } else if missing_components {
        glyph(Glyph::SlightlyHappySmiley)
    } else {
        glyph(Glyph::HappySmiley)
    };
    table.add_many([
        Cell::uint(pcr),
        Cell::string(glyph(Glyph::FullBlock)).color_string(color_for_pcr(pcr)),
        Cell::string(emoji),
        Cell::opt_string(tpm2_pcr_index_to_string(pcr)),
        if seen {
            Cell::uint(register.n_measurements)
        } else {
            Cell::empty()
        },
    ]);

    let checks = [
        (hash_match, seen),
        (fully_recognized, seen),
        (!missing_components, has_components),
    ];
    for (ok, relevant) in checks {
        table.add(if args.json_format_flags.enabled() {
            Cell::new(CellData::BooleanCheckmark(ok))
        } else {
            Cell::string(if relevant { glyph_check_mark(ok) } else { " " })
                .color(ansi_highlight_green_red(ok))
        });
    }

    for b in &register.banks {
        let cell = if b.calculated.is_empty() {
            Cell::empty()
        } else {
            Cell::string(hash_text(args, &b.calculated))
        };
        table.add(if is_unset_pcr(&b.calculated) {
            cell.color(ansi_grey())
        } else {
            cell
        });
    }
    for b in &register.banks {
        let cell = Cell::string(hash_text(args, &b.observed));
        table.add(if !hash_match {
            cell.color(ansi_highlight_red())
        } else if is_unset_pcr(&b.observed) {
            cell.color(ansi_grey())
        } else {
            cell
        });
    }
}

fn pcr_table(args: &Args, el: &EventLog) -> Table {
    let n_algorithms = el.algorithms.len();
    let mut table = Table::new_raw(8 + n_algorithms * 2);
    table.set_ersatz_string(TableErsatz::Dash);
    table.add_many([
        header("pcr").align_percent(100),
        header(""),
        header(""),
        header("pcrname"),
        header("count").align_percent(100),
        header("h").align_percent(100),
        header("r").align_percent(100),
        header("c").align_percent(100),
    ]);
    add_algorithm_columns(args, el, &mut table, 8, Some(("Calculated", "calculated")));
    add_algorithm_columns(
        args,
        el,
        &mut table,
        8 + n_algorithms,
        Some(("Observed", "observed")),
    );
    // The block of color and the emoji
    if args.json_format_flags.enabled() {
        table.hide_column_from_display(&[1, 2]);
    } else if !emoji_enabled() {
        table.hide_column_from_display(&[2]);
    }
    table.set_json_field_name(5, "hashMatchesEventLog");
    table.set_json_field_name(6, "allEventsMatched");
    table.set_json_field_name(7, "noMissingComponents");

    for pcr in 0..TPM2_PCRS_MAX {
        if args.pcr_mask == 0 || args.pcr_mask & 1 << pcr != 0 {
            pcr_table_row(args, el, pcr, &mut table);
        }
    }
    table
}

pub fn verb_show_log(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let el = event_log_load_and_process(args)?;
    let mut log = log_table(args, &el);
    let mut pcrs = pcr_table(args, &el);
    if args.json_format_flags.enabled() {
        let object = Builder::new()
            .pair("log", log.to_json())
            .pair("pcrs", pcrs.to_json())
            .build();
        json::dump(Some(&object), args.json_format_flags, &mut stdout())
            .map_err(|e| log_error_errno!(e, "Failed to dump JSON object"))?;
        return Ok(0);
    }
    println!();
    log.print_with_pager(args.json_format_flags, args.pager_flags, true)?;
    println!();
    pcrs.print_with_pager(args.json_format_flags, args.pager_flags, true)?;
    // less forgets the color at the end of a long line, hence each has its own.
    let (grey, normal) = (ansi_grey(), ansi_normal());
    println!(
        "\n{grey}Legend: H \u{2192} PCR hash value matches event log{normal}\n\
         {grey}        R \u{2192} All event log records for this PCR have a matching component{normal}\n\
         {grey}        C \u{2192} Component exists and found in event log{normal}"
    );
    Ok(0)
}

/// A record in the TCG's Canonical Event Log format. `recnum` counts them.
pub fn event_log_record_to_cel(record: &EventLogRecord, recnum: u64) -> Value {
    let digests: Vec<Value> = record
        .banks
        .iter()
        .map(|b| {
            Builder::new()
                .string("hashAlg", tpm2_hash_alg_to_string(b.algorithm))
                .hex("digest", &b.hash)
                .build()
        })
        .collect();
    let (content_type, content) = match &record.firmware {
        Some(f) => {
            let event_type = tpm2_log_event_type_to_string(f.event_type).map_or_else(
                || f.event_type.to_string(),
                |s| format!("EV_{}", s.replace('-', "_").to_ascii_uppercase()),
            );
            let content = Builder::new()
                .string("event_type", event_type.as_str())
                .hex("event_data", &f.payload)
                .build();
            (Some("pcclient_std"), Some(content))
        }
        None if record.userspace_event_type.is_some() => {
            (Some("systemd"), record.userspace_content.clone())
        }
        None => (None, None),
    };
    let register = match record.register {
        MeasuredInto::Pcr(pcr) => Builder::new().unsigned("pcr", pcr),
        MeasuredInto::NvIndex(nv_index) => Builder::new().unsigned("nv_index", nv_index),
    };
    register
        .unsigned("recnum", recnum)
        .pair("digests", digests)
        .non_null("content_type", content_type)
        .non_null("content", content)
        .build()
}

pub fn verb_show_cel(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let mut el = EventLog::new();
    el.load(args, true)?;
    let array: Value = el
        .records
        .iter()
        .zip(1..)
        .map(|(r, recnum)| event_log_record_to_cel(r, recnum))
        .collect();
    if args
        .json_format_flags
        .intersects(FormatFlags::PRETTY | FormatFlags::PRETTY_AUTO)
    {
        pager_open(args.pager_flags);
    }
    let _ = json::dump(Some(&array), args.json_format_flags, &mut stdout());
    Ok(0)
}

/// Where the components of a list are in relation to the ones given with --location=.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Location {
    Before,
    Between,
    After,
}

/// The line in front of the component `id`, if it is the first one after a location.
fn location_marker(args: &Args, location: &mut Location, id: &str) -> Option<String> {
    let past = |l: &Option<String>| l.clone().filter(|l| id >= l.as_str());
    let (start, end) = (past(&args.location_start), past(&args.location_end));
    match (*location, start, end) {
        (Location::Before, _, Some(end)) => {
            *location = Location::After;
            Some(format!(
                "{} location '{end}' {}",
                glyph(Glyph::ArrowRight),
                glyph(Glyph::ArrowLeft)
            ))
        }
        (Location::Before, Some(start), None) => {
            *location = Location::Between;
            Some(format!(
                "{} start location '{start}' {}",
                glyph(Glyph::TreeTop),
                glyph(Glyph::ArrowDown)
            ))
        }
        (Location::Between, _, Some(end)) => {
            *location = Location::After;
            Some(format!(
                "{} end location '{end}' {}",
                glyph(Glyph::TreeRight),
                glyph(Glyph::ArrowUp)
            ))
        }
        _ => None,
    }
}

pub fn verb_list_components(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let el = event_log_load_and_process_components(args)?;
    let json = args.json_format_flags.enabled();
    let mut table = Table::new(&["id", "variants"]);
    let mut location = Location::Before;
    for c in &el.components {
        if args.pcr_mask != 0 && args.pcr_mask & c.pcrs() == 0 {
            continue;
        }
        if !json && let Some(marker) = location_marker(args, &mut location, &c.id) {
            table.add_many([Cell::string(marker).color(ansi_grey()), Cell::empty()]);
        }
        for variant in &c.variants {
            table.add_many([
                Cell::string(c.id.as_str()),
                Cell::path(variant.path.as_str()),
            ]);
        }
    }

    if !table.is_empty() || json {
        table.print_with_pager(args.json_format_flags, args.pager_flags, true)?;
    }
    if !json {
        if table.is_empty() {
            println!("No components defined.");
        } else {
            println!("\n{} components listed.", table.rows() - 1);
        }
    }
    Ok(0)
}
