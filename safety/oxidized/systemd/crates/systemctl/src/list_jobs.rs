//! `src/systemctl/systemctl-list-jobs.c`

use sd_basic::ansi_color::{ansi_highlight, ansi_highlight_green, ansi_normal};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::strv::strv_fnmatch_or_empty;
use sd_basic::{Result, log_debug};
use sd_bus::{Bus, Message, ObjectPath};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};
use sd_bus_shared::bus_util::bus_log_parse_error;
use sd_shared::format_table::{Cell, Table, TableErsatz};
use sd_shared::log_error_synthetic;

use crate::systemctl::Context;
use crate::util::BusFocus;

struct JobInfo {
    id: u32,
    name: String,
    type_: String,
    state: String,
}

fn read_jobs(reply: &Message) -> Result<Vec<JobInfo>> {
    let jobs = reply
        .read::<Vec<(u32, String, String, String, ObjectPath, ObjectPath)>>()
        .map_err(bus_log_parse_error)?;
    Ok(jobs
        .into_iter()
        .map(|(id, name, type_, state, ..)| JobInfo {
            id,
            name,
            type_,
            state,
        })
        .collect())
}

fn output_waiting_jobs(bus: &Bus, table: &mut Table, id: u32, method: &str, prefix: &str) {
    let reply = match bus_call_method(bus, &BUS_SYSTEMD_MGR, method, &(id,)) {
        Ok(reply) => reply,
        Err(_) => {
            log_debug!("Failed to get waiting jobs for job {id}");
            return;
        }
    };
    for other in read_jobs(&reply).unwrap_or_default() {
        table.add_many([
            Cell::string(glyph(Glyph::TreeRight)),
            Cell::string(format!(
                "{prefix} {} ({}/{})",
                other.id, other.name, other.type_
            )),
            Cell::empty(),
            Cell::empty(),
        ]);
    }
}

fn output_jobs_list(c: &Context, bus: &Bus, jobs: &[JobInfo], skipped: bool) -> Result {
    if jobs.is_empty() {
        if c.show_legend() {
            println!(
                "{}No jobs {}.{}",
                ansi_highlight_green(),
                if skipped { "listed" } else { "running" },
                ansi_normal()
            );
        }
        return Ok(());
    }

    c.pager_open();

    let mut table = Table::new(&["job", "unit", "type", "state"]);
    table.set_header(c.show_legend());
    if c.full {
        table.set_width(0);
    }
    table.set_ersatz_string(TableErsatz::Dash);

    for j in jobs {
        let on = if j.state == "running" {
            ansi_highlight()
        } else {
            ""
        };
        table.add_many([
            Cell::uint(j.id),
            Cell::string(&j.name).color(on),
            Cell::string(&j.type_),
            Cell::string(&j.state).color(on),
        ]);
        if c.jobs_after {
            output_waiting_jobs(bus, &mut table, j.id, "GetJobAfter", "\tblocking job");
        }
        if c.jobs_before {
            output_waiting_jobs(bus, &mut table, j.id, "GetJobBefore", "\twaiting for job");
        }
    }
    table.print_or_warn()?;

    if c.show_legend() {
        println!(
            "\n{}{} jobs listed{}.",
            ansi_highlight(),
            jobs.len(),
            ansi_normal()
        );
    }
    Ok(())
}

pub fn verb_list_jobs(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus(BusFocus::Manager)?;
    let reply = bus_call_method(&bus, &BUS_SYSTEMD_MGR, "ListJobs", &())
        .map_err(|e| log_error_synthetic!(e.errno(), "Failed to list jobs: {e}"))?;

    let mut jobs = read_jobs(&reply)?;
    let all = jobs.len();
    jobs.retain(|j| {
        strv_fnmatch_or_empty(
            args.get(1..).unwrap_or_default(),
            &j.name,
            libc::FNM_NOESCAPE,
        )
    });

    c.pager_open();
    output_jobs_list(c, &bus, &jobs, jobs.len() != all)?;
    Ok(0)
}
