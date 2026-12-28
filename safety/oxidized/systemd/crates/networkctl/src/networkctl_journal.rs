use sd_basic::ansi_color::{colors_enabled, on_tty};
use sd_basic::{Result, log_error_errno};
use sd_journal::logs_show::{add_match_this_boot, add_matches_for_unit, show_journal};
use sd_journal::sd_journal::{
    Journal, JournalFlags, journal_add_match_pair, journal_add_matchf, sd_journal_add_disjunction,
    sd_journal_open,
};
use sd_shared::output_mode::{OutputFlags, OutputMode};
use sd_shared::pager::pager_have;

use crate::Context;

fn get_output_flags(c: &Context) -> OutputFlags {
    let mut flags = OutputFlags::BEGIN_NEWLINE;
    flags.set(OutputFlags::SHOW_ALL, c.all);
    flags.set(OutputFlags::FULL_WIDTH, c.full || !on_tty() || pager_have());
    flags.set(OutputFlags::COLOR, colors_enabled());
    flags
}

/// What the kernel, networkd and udevd said about the link.
fn add_matches_for_link(j: &mut Journal, ifindex: i32, ifname: &str) -> Result {
    journal_add_matchf(j, format_args!("_KERNEL_DEVICE=n{ifindex}"))?;
    sd_journal_add_disjunction(j)?;
    journal_add_match_pair(j, "INTERFACE", ifname)?;
    sd_journal_add_disjunction(j)?;
    journal_add_match_pair(j, "DEVICE", ifname)
}

/// Those about one link, or without one those of the services.
pub fn show_logs(c: &Context, link: Option<(i32, &str)>) -> Result {
    if c.lines == 0 {
        return Ok(());
    }

    let mut j = sd_journal_open(JournalFlags::LOCAL_ONLY | JournalFlags::ASSUME_IMMUTABLE)
        .map_err(|e| log_error_errno!(e, "Failed to open journal"))?;
    add_match_this_boot(&mut j, None)
        .map_err(|e| log_error_errno!(e, "Failed to add boot matches"))?;

    if let Some((ifindex, ifname)) = link {
        add_matches_for_link(&mut j, ifindex, ifname)
            .map_err(|e| log_error_errno!(e, "Failed to add link matches"))?;
    } else {
        for unit in [
            "systemd-networkd.service",
            "systemd-networkd-wait-online.service",
        ] {
            add_matches_for_unit(&mut j, unit)
                .map_err(|e| log_error_errno!(e, "Failed to add unit matches"))?;
        }
    }

    let mut stdout = sd_basic::stdio::stdout();
    show_journal(
        &mut stdout,
        &mut j,
        OutputMode::Short,
        0,
        0,
        c.lines,
        get_output_flags(c),
        &mut false,
    )
}
