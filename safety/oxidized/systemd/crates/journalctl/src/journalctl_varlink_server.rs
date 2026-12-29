//! `src/journal/journalctl-varlink-server.c`: `io.systemd.JournalAccess`, and the loop that serves it.

use std::collections::BTreeMap;
use std::os::fd::{AsRawFd, BorrowedFd};

use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::unit_name::UnitNameMangle;
use sd_basic::user_util::{UID_INVALID, uid_is_valid};
use sd_basic::{Errno, Result, log_error_errno, log_warning_errno};
use sd_journal::logs_show::{MatchUnitFlag, journal_entry_to_json};
use sd_journal::sd_journal::*;
use sd_shared::output_mode::OutputFlags;
use sd_varlink::interfaces::varlink_io_systemd_journal_access::VL_INTERFACE_IO_SYSTEMD_JOURNAL_ACCESS;
use sd_varlink::interfaces::varlink_io_systemd_metrics::VL_INTERFACE_IO_SYSTEMD_METRICS;
use sd_varlink::json::{self, Builder, DispatchField, Value, VariantType};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{Link, LinkId, MethodFlags, Server, ServerFlags};

use crate::journalctl::Args;
use crate::journalctl_filter::journal_add_unit_matches;
use crate::journalctl_metrics::{vl_method_describe_metrics, vl_method_list_metrics};

pub struct State {
    pub args: Args,
    /// The journals of the calls that want to be told about new entries
    follow: BTreeMap<LinkId, Journal>,
}

struct GetEntriesParameters {
    units: Vec<String>,
    user_units: Vec<String>,
    namespace: Option<String>,
    uid: libc::uid_t,
    priority: i32,
    limit: u64,
    follow: bool,
}

static GET_ENTRIES_DISPATCH_TABLE: &[DispatchField<GetEntriesParameters>] = sd_varlink::dispatch_table! {
    GetEntriesParameters;
    "units",     VariantType::Array,   json::dispatch_strv,      units,      0;
    "uid",       _,                    json::dispatch_uid_gid,   uid,        0;
    "userUnits", VariantType::Array,   json::dispatch_strv,      user_units, 0;
    "namespace", VariantType::String,  json::dispatch_string,    namespace,  0;
    "priority",  _,                    json::dispatch_log_level, priority,   0;
    "limit",     _,                    json::dispatch_uint64,    limit,      0;
    "follow",    VariantType::Boolean, json::dispatch_bool,      follow,     0;
};

/// Skips an entry that is damaged.
fn entry_to_json_and_send(j: &mut Journal, link: &Link<()>, follow: bool) -> Result {
    let Some(entry) = journal_entry_to_json(j, OutputFlags::SHOW_ALL, None)? else {
        return Ok(());
    };
    let reply = Builder::new().pair("entry", entry);
    if follow {
        link.notify(reply)
    } else {
        link.reply(reply)
    }
}

fn follow_drain(j: &mut Journal, link: &Link<()>) -> Result {
    while sd_journal_next(j)? {
        entry_to_json_and_send(j, link, true)?;
    }
    Ok(())
}

fn follow_dispatch(m: &mut State, link: &Link<()>) {
    let Some(j) = m.follow.get_mut(&link.id()) else {
        return;
    };
    let r = sd_journal_process(j).and_then(|event| {
        if event == JournalEvent::Nop {
            Ok(())
        } else {
            follow_drain(j, link)
        }
    });
    if let Err(e) = r {
        log_warning_errno!(e, "Failed to stream journal entries, completing call");
        m.follow.remove(&link.id());
        let _ = link.error_errno(e);
    }
}

pub fn vl_method_get_entries(
    m: &mut State,
    link: &Link<()>,
    parameters: &Value,
    _flags: MethodFlags,
) -> Result {
    let mut p = GetEntriesParameters {
        units: Vec::new(),
        user_units: Vec::new(),
        namespace: None,
        uid: UID_INVALID,
        priority: -1,
        limit: 0,
        follow: false,
    };
    link.dispatch(parameters, GET_ENTRIES_DISPATCH_TABLE, &mut p)?;

    if m.args.varlink_runtime_scope == Some(RuntimeScope::System)
        && !p.user_units.is_empty()
        && !uid_is_valid(p.uid)
    {
        return link.error_invalid_parameter_name("uid");
    }

    // The permissions of the socket decide who may read the journal, hence no polkit here.
    let immutable = if p.follow {
        JournalFlags::empty()
    } else {
        JournalFlags::ASSUME_IMMUTABLE
    };
    let mut j =
        sd_journal_open_namespace(p.namespace.as_deref(), JournalFlags::LOCAL_ONLY | immutable)?;

    match journal_add_unit_matches(
        &mut j,
        MatchUnitFlag::all(),
        UnitNameMangle::empty(),
        &p.units,
        p.uid,
        &p.user_units,
    ) {
        Err(Errno::ENODATA) => {
            return link.error("io.systemd.JournalAccess.NoMatches", Value::NULL);
        }
        r => r?,
    }

    if p.priority >= 0 {
        for i in 0..=p.priority {
            sd_journal_add_match(&mut j, format!("PRIORITY={i}").as_bytes())?;
        }
        sd_journal_add_conjunction(&mut j)?;
    }

    if p.follow {
        // Before reading, so that entries logged in between wake us up.
        sd_journal_get_fd(&mut j)?;
    }

    sd_journal_seek_tail(&mut j)?;

    if p.limit > 10000 {
        return link.error_invalid_parameter_name("limit");
    }
    let n = if p.limit == 0 { 100 } else { p.limit };

    let mut need_next = sd_journal_previous_skip(&mut j, n)? == 0;

    if !p.follow {
        link.set_sentinel(Some("io.systemd.JournalAccess.NoEntries"))?;
    }

    let mut n_sent = 0;
    while n_sent < n {
        if need_next && !sd_journal_next(&mut j)? {
            break;
        }
        need_next = true;
        entry_to_json_and_send(&mut j, link, p.follow)?;
        n_sent += 1;
    }

    if p.follow {
        if n_sent == 0 {
            // There is no entry that matches at all, so whatever comes from now on is new. Seeking to the
            // current time instead would miss what was logged in the meantime.
            sd_journal_seek_head(&mut j)?;
        }
        if m.follow.contains_key(&link.id()) {
            return Err(Errno::EBUSY);
        }
        m.follow.insert(link.defer(), j);
    }
    Ok(())
}

/// Serves until the last client is gone.
fn server_loop(server: &Server<State>, m: &mut State) -> Result {
    server.listen_auto()?;

    let mut had_connection = false;
    loop {
        if server.current_connections() > 0 {
            had_connection = true;
        } else if had_connection && !server.ready() {
            return Ok(());
        }

        let mut fds: Vec<(i32, i16)> = server
            .poll_items()
            .iter()
            .map(|i| (i.fd, i.events))
            .collect();
        let n_server = fds.len();
        let mut following = Vec::new();
        for (id, j) in &mut m.follow {
            let events = sd_journal_get_events(j)? as i16;
            fds.push((sd_journal_get_fd(j)?.as_raw_fd(), events));
            following.push(*id);
        }
        let mut fds: Vec<PollFd<'_>> = fds
            .into_iter()
            .map(|(fd, events)| {
                // SAFETY: server and journals keep it open until after the call.
                let fd = unsafe { BorrowedFd::borrow_raw(fd) };
                PollFd::new(fd, PollFlags::from_bits_truncate(events))
            })
            .collect();
        match poll(
            &mut fds,
            if server.ready() {
                PollTimeout::ZERO
            } else {
                PollTimeout::NONE
            },
        ) {
            Ok(_) => {}
            Err(Errno::EINTR) => continue,
            Err(e) => return Err(e),
        }

        for (id, fd) in following.into_iter().zip(&fds[n_server..]) {
            if fd.any() == Some(true)
                && let Some(link) = server.link(id)
            {
                follow_dispatch(m, &link);
            }
        }
        server.run_once(m, 0)?;
    }
}

pub fn vl_server(args: Args) -> Result {
    let server: Server<State> = varlink_server_new(ServerFlags::empty());

    // Both interfaces, no matter which socket activated us: they have the same access mode and group.
    server
        .add_interface_many(&[
            &VL_INTERFACE_IO_SYSTEMD_JOURNAL_ACCESS,
            &VL_INTERFACE_IO_SYSTEMD_METRICS,
        ])
        .map_err(|e| log_error_errno!(e, "Failed to add Varlink interfaces"))?;
    server
        .bind_method_many(&[
            ("io.systemd.JournalAccess.GetEntries", vl_method_get_entries),
            ("io.systemd.Metrics.List", vl_method_list_metrics),
            ("io.systemd.Metrics.Describe", vl_method_describe_metrics),
        ])
        .map_err(|e| log_error_errno!(e, "Failed to bind Varlink methods"))?;
    server.bind_disconnect(|m, link| {
        m.follow.remove(&link.id());
    });

    server_loop(
        &server,
        &mut State {
            args,
            follow: BTreeMap::new(),
        },
    )
    .map_err(|e| log_error_errno!(e, "Failed to run Varlink event loop"))
}
