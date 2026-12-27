//! `update` and `vacuum`

use std::rc::Rc;

use sd_basic::ansi_color::terminal_is_dumb;
use sd_basic::errno::strerror;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::{Errno, Result, log_error_errno, log_info};
use sd_bus::{Bus, Message, ObjectPath};
use sd_bus_shared::bus_locator::{BUS_SYSUPDATE_MGR, BusLocator, bus_call_method};
use sd_bus_shared::bus_map_properties::{BusPropertiesMap, bus_message_map_all_properties};
use sd_bus_shared::bus_property;
use sd_bus_shared::bus_util::{bus_log_parse_error, bus_log_parse_error_debug};
use sd_shared::ansi_color::{ansi_highlight_green, ansi_highlight_red, ansi_normal};
use sd_shared::format_table::Table;
use sd_shared::pretty_print::{clear_progress_bar, draw_progress_bar};

use crate::sysupdate_util::reboot_now;

use super::client::{Client, Next, Operation, Progress};
use super::{
    Arguments, call_target, ensure_targets, log_bad_targets, log_bus_error, log_no_targets,
    parse_targets,
};

/// One line for each target, and the total. All of them are drawn again over the old ones each time.
fn update_render_progress(c: &Client, exiting: bool) {
    let mut n = u32::try_from(c.progress.len()).unwrap_or(u32::MAX - 1);
    let Some((last, _)) = c.progress.last() else {
        return;
    };
    let dumb = terminal_is_dumb();
    if !dumb {
        // Scroll the terminal if there is no room, go back, save the position, and hide the cursor.
        eprint!(
            "{}\x1B[{}F\x1B7\x1B[?25l",
            "\n".repeat(c.progress.len() + 1),
            n + 1
        );
    }

    let cross = format!(
        "{}{}{}",
        ansi_highlight_red(),
        glyph(Glyph::CrossMark),
        ansi_normal()
    );
    let check = format!(
        "{}{}{}",
        ansi_highlight_green(),
        glyph(Glyph::CheckMark),
        ansi_normal()
    );
    let mut total = 0;
    for (target, progress) in &c.progress {
        let status = match progress {
            Progress::Acquiring(percent) => {
                draw_progress_bar(Some(target), f64::from(*percent));
                eprintln!();
                total += percent;
                continue;
            }
            Progress::Failed => format!("{cross} Unknown failure"),
            Progress::Error(Errno::EALREADY) => format!("{check} Already up-to-date"),
            Progress::Error(Errno::EUCLEAN) => format!(
                "{cross} Update is already acquired and partially installed. Vacuum it to try installing again."
            ),
            Progress::Error(e) => format!("{cross} {}", strerror(*e)),
            Progress::Acquired => format!("{} Installing", glyph(Glyph::Download)),
            Progress::Done => format!("{check} Done"),
        };
        clear_progress_bar(Some(target));
        eprintln!("{target}: {status}");
        if *progress == Progress::Error(Errno::EALREADY) {
            // There was nothing to do for it, so it does not count.
            n -= 1;
        } else {
            total += 100;
        }
    }

    if n > 1 {
        if exiting {
            clear_progress_bar(Some(last));
        } else {
            draw_progress_bar(Some("Total"), f64::from(total) / f64::from(n));
            if dumb {
                eprintln!();
            }
        }
    }
    match (dumb, exiting) {
        // Show the cursor again.
        (false, true) => eprint!("\x1B[?25h"),
        // Restore its position.
        (false, false) => eprint!("\x1B8"),
        (true, false) => eprintln!("------"),
        (true, true) => {}
    }
}

fn set_progress(c: &mut Client, id: usize, progress: Progress) -> Result {
    let target_id = c.operation(id)?.target_id.clone();
    c.progress.insert(target_id, progress);
    Ok(())
}

fn update_properties_changed(c: &mut Client, id: usize, m: &Message) -> Result<Next> {
    #[derive(Default)]
    struct Properties {
        progress: Option<u32>,
    }
    const MAP: &[BusPropertiesMap<Properties>] = &[bus_property!("Progress", "u", => |p, _, m| {
        p.progress = Some(m.read()?);
        Ok(())
    })];

    // Whatever is wrong with the signal is no reason to give up.
    let interface: &str = match m.read() {
        Ok(interface) => interface,
        Err(e) => {
            bus_log_parse_error_debug(e);
            return Ok(Next::Continue);
        }
    };
    if interface != "org.freedesktop.sysupdate1.Job" {
        return Ok(Next::Continue);
    }
    let mut p = Properties::default();
    if bus_message_map_all_properties(m, MAP, &mut p).is_ok()
        && let Some(progress) = p.progress.filter(|p| *p != u32::MAX)
    {
        set_progress(c, id, Progress::Acquiring(progress))?;
    }
    Ok(Next::Continue)
}

/// Subscribes to the progress of the job, in place of that of the last one.
fn watch_job(c: &mut Client, id: usize, job_path: &str) -> Result {
    c.operation(id)?.job_properties_slot = None;
    let slot = c
        .match_signal(
            id,
            job_path,
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
            update_properties_changed,
        )
        .map_err(|e| {
            let target_id = c.operation(id).map(|o| o.target_id.clone());
            log_bus_error(
                &e.into(),
                target_id.ok().as_deref(),
                "listen for PropertiesChanged",
            )
        })?;
    c.operation(id)?.job_properties_slot = Some(slot);
    Ok(())
}

/// Subscribes to the end of jobs, before there is one so that we do not miss it.
fn watch_jobs(c: &mut Client, id: usize, handler: super::client::ReplyHandler) -> Result {
    c.operation(id)?.job_finished_slot = None;
    let slot = c
        .match_signal(
            id,
            BUS_SYSUPDATE_MGR.path,
            BUS_SYSUPDATE_MGR.interface,
            "JobRemoved",
            handler,
        )
        .map_err(|e| {
            let target_id = c.operation(id).map(|o| o.target_id.clone());
            log_bus_error(
                &e.into(),
                target_id.ok().as_deref(),
                "listen for JobRemoved",
            )
        })?;
    c.operation(id)?.job_finished_slot = Some(slot);
    Ok(())
}

fn update_install_started(c: &mut Client, id: usize, reply: &Message) -> Result<Next> {
    if let Some(e) = reply.error() {
        set_progress(c, id, Progress::Error(e.errno()))?;
        return Ok(Next::Finished);
    }
    let (_, job_id, job_path): (&str, u64, ObjectPath) =
        reply.read_args().map_err(bus_log_parse_error)?;
    let job_path = String::from(job_path);
    let o = c.operation(id)?;
    o.job_id = job_id;
    o.job_path = Some(job_path.clone());
    set_progress(c, id, Progress::Acquired)?;
    watch_job(c, id, &job_path)?;
    Ok(Next::Continue)
}

/// How the job of the operation ended, `None` if the signal is about another one.
fn read_job_removed(
    c: &mut Client,
    id: usize,
    m: &Message,
    success: Progress,
) -> Result<Option<Progress>> {
    let (job_id, _, status): (u64, ObjectPath, i32) =
        m.read_args().map_err(bus_log_parse_error_debug)?;
    if job_id != c.operation(id)?.job_id {
        return Ok(None);
    }
    Ok(Some(match status {
        0 => success,
        status if status > 0 => Progress::Failed,
        status => Progress::Error(Errno::from_raw(-status)),
    }))
}

fn update_install_finished(c: &mut Client, id: usize, m: &Message) -> Result<Next> {
    let Some(progress) = read_job_removed(c, id, m, Progress::Done)? else {
        return Ok(Next::Continue);
    };
    set_progress(c, id, progress)?;
    Ok(Next::Finished)
}

fn update_acquire_finished(c: &mut Client, id: usize, m: &Message) -> Result<Next> {
    let Some(progress) = read_job_removed(c, id, m, Progress::Acquired)? else {
        return Ok(Next::Continue);
    };
    set_progress(c, id, progress)?;
    if progress != Progress::Acquired {
        return Ok(Next::Finished);
    }

    // The installation goes on in the same line of the terminal.
    watch_jobs(c, id, update_install_finished)?;
    let version = c.operation(id)?.requested_version.clone();
    c.call(id, "Install", &(version, 0u64), update_install_started)
        .map_err(|e| {
            let target_id = c.operation(id).map(|o| o.target_id.clone());
            log_bus_error(&e.into(), target_id.ok().as_deref(), "call Install")
        })?;
    Ok(Next::Continue)
}

fn update_acquire_started(c: &mut Client, id: usize, reply: &Message) -> Result<Next> {
    if let Some(e) = reply.error() {
        set_progress(c, id, Progress::Error(e.errno()))?;
        return Ok(Next::Finished);
    }
    let (new_version, job_id, job_path): (&str, u64, ObjectPath) =
        reply.read_args().map_err(bus_log_parse_error)?;
    let new_version = if new_version.is_empty() {
        "latest"
    } else {
        new_version
    };
    let job_path = String::from(job_path);

    let o = c.operation(id)?;
    if !o.target_id.contains('@') {
        o.target_id = format!("{}@{new_version}", o.target_id);
    }
    o.job_id = job_id;
    o.job_path = Some(job_path.clone());
    set_progress(c, id, Progress::Acquiring(0))?;
    watch_job(c, id, &job_path)?;
    Ok(Next::Continue)
}

/// Cancels the jobs that are still running when the loop was interrupted.
fn update_interrupted(c: &mut Client) {
    let jobs: Vec<_> = c
        .operations
        .values()
        .filter_map(|o| Some((o.target_id.clone(), o.job_path.clone()?)))
        .collect();
    for (target_id, job_path) in jobs {
        let locator = BusLocator {
            destination: BUS_SYSUPDATE_MGR.destination,
            path: &job_path,
            interface: "org.freedesktop.sysupdate1.Job",
        };
        match bus_call_method(&c.bus, &locator, "Cancel", &()) {
            Ok(_) => {
                c.progress
                    .insert(target_id, Progress::Error(Errno::ECANCELED));
            }
            Err(e) => {
                log_bus_error(&e, None, "call Cancel");
            }
        }
    }
}

/// Returns whether anything was done.
pub fn do_update(args: &Arguments, targets: &[String]) -> Result<bool> {
    let parsed =
        parse_targets(targets, true).map_err(|e| log_error_errno!(e, "Could not parse targets"))?;
    let mut c = Client::new(args, Table::new_raw(1))?;
    for (target, (target_path, version)) in targets.iter().zip(parsed) {
        let mut o = Operation::new(&target_path, target);
        o.requested_version.clone_from(&version);
        let id = c.add(o);
        watch_jobs(&mut c, id, update_acquire_finished)?;
        c.call(id, "Acquire", &(version, 0u64), update_acquire_started)
            .map_err(|e| log_bus_error(&e.into(), Some(target), "call Acquire"))?;
    }
    c.daemon
        .event
        .add_post(Rc::new(|c: &mut Client, _, _| {
            update_render_progress(c, false);
            Ok(())
        }))
        .map_err(|e| log_error_errno!(e, "Failed to add progress rendering callback"))?;
    let r = c.run();
    update_interrupted(&mut c);
    update_render_progress(&c, true);
    r?;

    let mut did_anything = false;
    for progress in c.progress.values() {
        match progress {
            Progress::Error(Errno::EALREADY) => {}
            // Upstream returns a failure here that means "did something" to the callers.
            Progress::Failed => return Ok(true),
            Progress::Error(e) => return Err(*e),
            Progress::Acquiring(_) | Progress::Acquired | Progress::Done => did_anything = true,
        }
    }
    Ok(did_anything)
}

pub(super) fn verb_update(argv: &[String], _: usize, args: &mut Arguments) -> Result<i32> {
    let targets = ensure_targets(&args.bus()?, &argv[1..])
        .map_err(|e| log_error_errno!(e, "Could not find targets"))?;
    let did_anything = do_update(args, &targets)?;
    if args.reboot {
        if did_anything {
            reboot_now()?;
        } else {
            log_info!("Nothing was updated... skipping reboot.");
        }
    }
    Ok(0)
}

/// Returns whether anything was deleted.
pub fn do_vacuum(bus: &Bus, target: &str, path: &str) -> Result<bool> {
    let reply = call_target(bus, path, "Vacuum", &())
        .map_err(|e| log_bus_error(&e, Some(target), "call Vacuum"))?;
    let (count, disabled): (u32, u32) = reply.read_args().map_err(bus_log_parse_error)?;
    if count > 0 && disabled > 0 {
        log_info!("Deleted {count} instance(s) and {disabled} disabled transfer(s) of {target}.");
    } else if count > 0 {
        log_info!("Deleted {count} instance(s) of {target}.");
    } else if disabled > 0 {
        log_info!("Deleted {disabled} disabled transfer(s) of {target}.");
    } else {
        log_info!("Found nothing to delete for {target}.");
    }
    Ok(count > 0 || disabled > 0)
}

pub(super) fn verb_vacuum(argv: &[String], _: usize, args: &mut Arguments) -> Result<i32> {
    let bus = args.bus()?;
    let targets = ensure_targets(&bus, &argv[1..]).map_err(log_no_targets)?;
    let parsed = parse_targets(&targets, false).map_err(log_bad_targets)?;
    for (target, (path, _)) in targets.iter().zip(&parsed) {
        do_vacuum(&bus, target, path)?;
    }
    Ok(0)
}
