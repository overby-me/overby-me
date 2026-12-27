//! `src/journal/journalctl-metrics.c`

use sd_basic::{Result, log_debug_errno, log_warning};
use sd_journal::logs_show::journal_entry_to_json;
use sd_journal::sd_journal::*;
use sd_shared::metrics::{
    MetricFamily, MetricFamilyType, metric_build_send, metrics_method_describe, metrics_method_list,
};
use sd_shared::output_mode::OutputFlags;
use sd_varlink::json::Value;
use sd_varlink::{Link, MethodFlags};

use crate::journalctl_filter::add_filters;
use crate::journalctl_varlink_server::State;

/// For --lines= "all" or not set, so that there always is a limit.
const N_RECENT_HIGH_PRIORITY: u64 = 10;

/// Limits how far to go back in the journal.
const RECENT_HIGH_PRIORITY_SCAN_FACTOR: u64 = 50;

type Family = MetricFamily<State, ()>;

fn recent_high_priority_generate(mf: &Family, link: &Link<()>, m: &mut State) -> Result {
    let mut j = sd_journal_open(
        JournalFlags::LOCAL_ONLY | JournalFlags::SYSTEM | JournalFlags::ASSUME_IMMUTABLE,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to open journal, ignoring"))?;

    add_filters(&mut m.args, &mut j, &[])
        .map_err(|e| log_debug_errno!(e, "Failed to add journal filters"))?;

    sd_journal_seek_tail(&mut j)
        .map_err(|e| log_debug_errno!(e, "Failed to seek to journal tail"))?;

    if m.args.lines_oldest {
        log_warning!("--lines=+N is not supported when serving the metrics interface, ignoring.");
    }
    let max_lines = if m.args.lines_needs_seek_end() {
        m.args.lines as u64
    } else {
        N_RECENT_HIGH_PRIORITY
    };
    let max_scan = max_lines * RECENT_HIGH_PRIORITY_SCAN_FACTOR;

    let (mut found, mut scanned) = (0, 0);
    while found < max_lines && scanned < max_scan {
        scanned += 1;
        if !sd_journal_previous(&mut j)
            .map_err(|e| log_debug_errno!(e, "Failed to iterate to previous journal entry"))?
        {
            break;
        }

        let entry = match journal_entry_to_json(
            &mut j,
            OutputFlags::SHOW_ALL | OutputFlags::SKIP_UNPRINTABLE,
            None,
        ) {
            Err(e) => {
                log_debug_errno!(e, "Failed to convert journal entry to JSON, skipping entry");
                continue;
            }
            Ok(None) => continue,
            Ok(Some(entry)) => entry,
        };
        let ident = entry
            .get("SYSLOG_IDENTIFIER")
            .and_then(Value::as_str)
            .map(str::to_owned);
        metric_build_send(mf, link, ident.as_deref(), entry, None)
            .map_err(|e| log_debug_errno!(e, "Failed to send journal metric"))?;
        found += 1;
    }
    Ok(())
}

static JOURNAL_METRIC_FAMILY_TABLE: &[Family] = &[MetricFamily {
    name: "io.systemd.Journal.HighPriorityMessage",
    description: "The most recent high-priority journal messages",
    type_: MetricFamilyType::Object,
    generate: Some(recent_high_priority_generate),
}];

pub fn vl_method_describe_metrics(
    _m: &mut State,
    link: &Link<()>,
    parameters: &Value,
    _flags: MethodFlags,
) -> Result {
    metrics_method_describe(JOURNAL_METRIC_FAMILY_TABLE, link, parameters)
}

pub fn vl_method_list_metrics(
    m: &mut State,
    link: &Link<()>,
    parameters: &Value,
    _flags: MethodFlags,
) -> Result {
    metrics_method_list(JOURNAL_METRIC_FAMILY_TABLE, link, parameters, m)
}
