//! `src/oom/oomd-manager.c`: which cgroups are monitored, and what happens when they need too much.

use std::os::fd::OwnedFd;
use std::rc::Rc;

use indexmap::IndexMap;
use sd_basic::cgroup_util::{
    cg_enumerate_subgroups, cg_get_attribute_as_bool, cg_get_owner, cg_read_subgroup,
};
use sd_basic::daemon_util::{NOTIFY_READY_MESSAGE, notify_reloading};
use sd_basic::parse_util::store_loadavg_fixed_point;
use sd_basic::path_util::{path_compare, path_is_normalized, path_join};
use sd_basic::percent_util::{format_permyriad_as_percent, uint32_scale_to_permyriad};
use sd_basic::sd_daemon::sd_notify;
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec, format_timespan, now, usec_add};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error, log_error_errno, log_notice,
    log_notice_errno, log_warning, string_table,
};
use sd_bus::bus_util::bus_open_system_watch_bind_with_description;
use sd_daemon_shared::bus_event::{bus_attach_event, bus_request_name_async};
use sd_daemon_shared::bus_object::bus_add_implementation;
use sd_daemon_shared::daemon::set_signal_exit;
use sd_daemon_shared::event_source::add_signal;
use sd_daemon_shared::{AttachedClient, AttachedServer, Daemon, VarlinkLink, application};
use sd_event::{Enabled, SourceId};
use sd_varlink::interfaces::varlink_io_systemd_oom::VL_INTERFACE_IO_SYSTEMD_OOM;
use sd_varlink::interfaces::varlink_io_systemd_service::{
    VL_INTERFACE_IO_SYSTEMD_SERVICE, varlink_method_get_environment, varlink_method_get_log_level,
    varlink_method_ping, varlink_method_set_log_level,
};
use sd_varlink::json::{self, DispatchField, DispatchFlags, MANDATORY, Value, VariantType};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{MethodFlags, MethodFn, Reply, ServerFlags, Varlink, dispatch_table};

use crate::oomd_conf::{Config, OomdAction, OomdRuleset, Rulesets, manager_parse_config_file};
use crate::oomd_manager_bus::BUS_OBJECTS;
use crate::oomd_util::{
    CGroupContexts, OomdCGroupContext, OomdKillState, OomdSystemContext, empty_to_root,
    format_loadavg, oomd_cgroup_kill_mark, oomd_dump_memory_pressure_cgroup_context,
    oomd_dump_swap_cgroup_context, oomd_dump_system_context, oomd_insert_cgroup_context,
    oomd_mem_available_below, oomd_pressure_above, oomd_select_by_pgscan_rate,
    oomd_select_by_swap_usage, oomd_swap_free_below, oomd_system_context_acquire,
    oomd_update_cgroup_contexts_between_hashmaps,
};

const SWAP_INTERVAL_USEC: Usec = 150_000;
/// The pressure counters lag by about two seconds, so looking at them more often would only waste CPU time.
const MEM_PRESSURE_INTERVAL_USEC: Usec = USEC_PER_SEC;
const RULESETS_INTERVAL_USEC: Usec = MEM_PRESSURE_INTERVAL_USEC;

/// Only cgroups that use more than this share of all swap are killed because of swap.
const THRESHOLD_SWAP_USED_PERCENT: u64 = 5;

const RECLAIM_DURATION_USEC: Usec = 30 * USEC_PER_SEC;
const POST_ACTION_DELAY_USEC: Usec = 15 * USEC_PER_SEC;

const VARLINK_PATH_MANAGED_OOM_SYSTEM: &str = "/run/systemd/io.systemd.ManagedOOM";
const VARLINK_PATH_MANAGED_OOM_USER: &str = "/run/systemd/oom/io.systemd.ManagedOOM";

string_table! {
    enum ManagedOomMode {
        Auto = "auto",
        Kill = "kill",
    }
}

pub struct Manager {
    pub daemon: Daemon<Manager>,
    pub dry_run: bool,
    pub conf: Config,

    /// Cgroups with ManagedOOMSwap=kill.
    monitored_swap: CGroupContexts,
    /// Those with ManagedOOMMemoryPressure=kill, and the ones below them that can be killed.
    monitored_mem_pressure: CGroupContexts,
    mem_pressure_candidates: CGroupContexts,
    /// The same about those with OOMRules=.
    monitored_rules: CGroupContexts,
    rules_candidates: CGroupContexts,

    system_context: OomdSystemContext,
    /// The pressure counters are out of date right after a kill, and must not lead to the next one.
    mem_pressure_post_action_delay_start: Usec,
    rules_post_action_delay_start: Usec,

    swap_context_event_source: Option<SourceId>,
    rules_context_event_source: Option<SourceId>,

    /// PID 1 tells us about system units by this connection. The managers of users connect to our server.
    varlink_client: Option<AttachedClient>,
    varlink_server: Option<AttachedServer<Manager>>,

    /// By path of the cgroup.
    pub kill_states: IndexMap<String, OomdKillState>,
    pub rulesets: Rulesets,
}

application!(Manager, daemon);

struct ManagedOomMessage {
    mode: Option<ManagedOomMode>,
    path: Option<String>,
    property: Option<String>,
    limit: u32,
    duration: Usec,
    rules: Vec<String>,
}

const MESSAGE_TABLE: &[DispatchField<ManagedOomMessage>] = dispatch_table! { ManagedOomMessage;
    "mode", VariantType::String, dispatch_managed_oom_mode, mode, MANDATORY;
    "path", VariantType::String, json::dispatch_string, path, MANDATORY;
    "property", VariantType::String, json::dispatch_string, property, MANDATORY;
    "limit", _, json::dispatch_uint32, limit, 0;
    "duration", _, json::dispatch_uint64, duration, 0;
    "rules", _, json::dispatch_strv, rules, 0;
};

fn dispatch_managed_oom_mode(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    mode: &mut Option<ManagedOomMode>,
) -> Result {
    json::dispatch_enum(name, v, flags, mode, ManagedOomMode::from_string)
}

fn forget_start_time<'a>(rulesets: impl IntoIterator<Item = &'a mut OomdRuleset>, path: &str) {
    for ruleset in rulesets {
        ruleset.start_times.shift_remove(path);
    }
}

fn set_rules(m: &mut Manager, path: &str, mut rules: Vec<String>) {
    // Without any the cgroup is reported as "auto".
    if rules.is_empty() {
        return;
    }
    if !m.monitored_rules.contains_key(path)
        && let Err(e) = oomd_insert_cgroup_context(None, &mut m.monitored_rules, path)
    {
        log_debug_errno!(e, "Failed to insert message, ignoring");
        return;
    }
    let Some(ctx) = m.monitored_rules.get_mut(path) else {
        return;
    };

    // The timers of rules that stay go on.
    for old_rule in ctx.rules.iter().filter(|r| !rules.contains(r)) {
        forget_start_time(m.rulesets.get_mut(old_rule), path);
    }
    let mut seen = std::collections::HashSet::new();
    rules.retain(|r| seen.insert(r.clone()));
    for rule in rules.iter().filter(|r| !m.rulesets.contains_key(*r)) {
        log_warning!("Cgroup {path} references undefined ruleset '{rule}', it will be ignored.");
    }
    ctx.rules = rules;
}

/// An error if the sender asks for something it may not. Everything else that is wrong is skipped.
fn process_managed_oom_cgroup(m: &mut Manager, uid: u32, c: &Value) -> Result {
    let mut message = ManagedOomMessage {
        mode: None,
        path: None,
        property: None,
        limit: 0,
        duration: USEC_INFINITY,
        rules: Vec::new(),
    };
    if !c.is_object()
        || json::dispatch(c, MESSAGE_TABLE, DispatchFlags::empty(), &mut message).is_err()
    {
        return Ok(());
    }
    let path = message.path.unwrap_or_default();
    let property = message.property.unwrap_or_default();
    let key = empty_to_root(&path);

    if !path_is_normalized(key) {
        log_debug!("Received non-normalized cgroup path '{path}', ignoring.");
        return Ok(());
    }
    if uid != 0 {
        let cg_uid = match cg_get_owner(&path) {
            Ok(cg_uid) => cg_uid,
            Err(e) => {
                log_debug_errno!(e, "Failed to get cgroup {path} owner uid");
                return Ok(());
            }
        };
        if uid != cg_uid {
            log_error!("cgroup path owner UID does not match sender uid ({uid} != {cg_uid})");
            return Err(Errno::EPERM);
        }
    }

    let monitored = match property.as_str() {
        "ManagedOOMSwap" => &mut m.monitored_swap,
        "OOMRules" => &mut m.monitored_rules,
        "ManagedOOMMemoryPressure" => &mut m.monitored_mem_pressure,
        _ => {
            log_debug!("Unknown property '{property}', ignoring.");
            return Ok(());
        }
    };
    if message.mode == Some(ManagedOomMode::Auto) {
        monitored.shift_remove(key);
        if property == "OOMRules" {
            forget_start_time(m.rulesets.values_mut(), key);
        }
        return Ok(());
    }
    if property == "OOMRules" {
        set_rules(m, key, message.rules);
        return Ok(());
    }

    let is_pressure = property == "ManagedOOMMemoryPressure";
    let mut limit = m.conf.default_mem_pressure_limit;
    if is_pressure && message.limit > 0 {
        let permyriad = uint32_scale_to_permyriad(message.limit) as u64;
        match store_loadavg_fixed_point(permyriad / 100, permyriad % 100) {
            Ok(l) => limit = l,
            Err(_) => return Ok(()),
        }
    }
    let duration = if is_pressure && message.duration != USEC_INFINITY {
        message.duration
    } else {
        m.conf.default_mem_pressure_duration_usec
    };

    if let Err(e) = oomd_insert_cgroup_context(None, monitored, key)
        && e != Errno::EEXIST
    {
        log_debug_errno!(e, "Failed to insert message, ignoring");
    }
    // Also if it was there before, as the settings can change.
    if let Some(ctx) = monitored.get_mut(key) {
        ctx.mem_pressure_limit = limit;
        ctx.mem_pressure_duration_usec = duration;
    }
    Ok(())
}

fn process_managed_oom_message(m: &mut Manager, uid: u32, parameters: &Value) -> Result {
    let cgroups = parameters.get("cgroups").ok_or(Errno::EINVAL)?;
    for c in cgroups.as_array().into_iter().flatten() {
        process_managed_oom_cgroup(m, uid, c)?;
    }

    // No need to wake up all the time for nothing.
    let sources = [
        (
            m.swap_context_event_source,
            m.monitored_swap.is_empty(),
            "swap",
        ),
        (
            m.rules_context_event_source,
            m.monitored_rules.is_empty(),
            "rules",
        ),
    ];
    for (source, is_empty, what) in sources {
        if let Some(source) = source {
            let enabled = if is_empty { Enabled::Off } else { Enabled::On };
            m.daemon.event.set_enabled(source, enabled).map_err(|e| {
                log_error_errno!(e, "Failed to toggle enabled state of {what} context source")
            })?;
        }
    }
    Ok(())
}

fn process_managed_oom_request(
    m: &mut Manager,
    link: &VarlinkLink<Manager>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let uid = link
        .peer_uid()
        .map_err(|e| log_error_errno!(e, "Failed to get varlink peer uid"))?;
    process_managed_oom_message(m, uid, parameters)
}

#[expect(clippy::needless_pass_by_value, reason = "the type of a reply handler")]
fn process_managed_oom_reply(m: &mut Manager, link: &AttachedClient, reply: Reply) {
    let continues = reply.continues();
    if let Some(e) = &reply.error_id {
        log_debug!("Error getting ManagedOOM cgroups: {e}");
    } else {
        let uid = link.varlink().peer_uid();
        match uid {
            Ok(uid) => drop(process_managed_oom_message(m, uid, &reply.parameters)),
            Err(e) => {
                log_error_errno!(e, "Failed to get varlink peer uid");
            }
        }
    }
    // The next timer connects again.
    if !continues {
        link.close(m);
        m.varlink_client = None;
    }
}

// Cgroups below the monitored ones

/// Those that have processes, or that are only killed as a whole. EEXIST and the like if there are none below `path`
/// and it could not be added itself.
fn recursively_get_cgroup_context(new: &mut CGroupContexts, path: &str) -> Result {
    let mut d = cg_enumerate_subgroups(path)?;
    let mut subpath = cg_read_subgroup(&mut d)?;
    if subpath.is_none() {
        if let Err(e) = oomd_insert_cgroup_context(None, new, path) {
            log_debug_errno!(e, "Failed to insert context for {path}, ignoring");
        }
        return Ok(());
    }
    while let Some(name) = subpath {
        let cg_path = path_join(&[empty_to_root(path), &name]);
        match cg_get_attribute_as_bool(&cg_path, "memory.oom.group") {
            // Removed in the meantime, probably.
            Err(e) => drop(log_debug_errno!(
                e,
                "Failed to read memory.oom.group from {cg_path}, ignoring"
            )),
            Ok(oom_group) => {
                let r = if oom_group {
                    oomd_insert_cgroup_context(None, new, &cg_path)
                } else {
                    recursively_get_cgroup_context(new, &cg_path)
                };
                if let Err(e) = r {
                    log_debug_errno!(
                        e,
                        "Failed to insert or recursively get from {cg_path}, ignoring"
                    );
                }
            }
        }
        subpath = cg_read_subgroup(&mut d).unwrap_or(None);
    }
    Ok(())
}

/// Reads the state of all again, and forgets those that are gone.
fn update_monitored_cgroup_contexts(monitored: &mut CGroupContexts) {
    let mut new = CGroupContexts::new();
    for path in monitored.keys() {
        if let Err(e) = oomd_insert_cgroup_context(Some(monitored), &mut new, path)
            && !matches!(e, Errno::EEXIST | Errno::ENOENT)
        {
            log_debug_errno!(e, "Failed to insert context for {path}, ignoring");
        }
    }
    *monitored = new;
}

fn get_monitored_cgroup_contexts_candidates(monitored: &CGroupContexts) -> CGroupContexts {
    let mut candidates = CGroupContexts::new();
    for path in monitored.keys() {
        if let Err(e) = recursively_get_cgroup_context(&mut candidates, path) {
            log_debug_errno!(e, "Failed to recursively get contexts for {path}, ignoring");
        }
    }
    candidates
}

fn update_monitored_cgroup_contexts_candidates(
    monitored: &CGroupContexts,
    candidates: &mut CGroupContexts,
) {
    let mut new = get_monitored_cgroup_contexts_candidates(monitored);
    oomd_update_cgroup_contexts_between_hashmaps(candidates, &mut new);
    *candidates = new;
}

// The timers

fn acquire_managed_oom_connect(m: &mut Manager) -> Result {
    let address = VARLINK_PATH_MANAGED_OOM_SYSTEM;
    let mut link = Varlink::connect_address(address)
        .map_err(|e| log_error_errno!(e, "Failed to connect to {address}"))?;
    link.set_description("oomd");
    link.set_relative_timeout(USEC_INFINITY);
    link.observe("io.systemd.ManagedOOM.SubscribeManagedOOMCGroups", ())
        .map_err(|e| log_error_errno!(e, "Failed to observe varlink call"))?;
    let client = AttachedClient::attach(m, link, 0, Rc::new(process_managed_oom_reply))
        .map_err(|e| log_error_errno!(e, "Failed to attach varlink connection to event loop"))?;
    m.varlink_client = Some(client);
    Ok(())
}

fn rearm(m: &mut Manager, s: SourceId, interval: Usec) -> Result {
    m.daemon
        .event
        .set_time_relative(s, interval)
        .map_err(|e| log_error_errno!(e, "Failed to set relative time for timer"))?;
    // The connection may have been lost.
    if m.varlink_client.is_none() {
        acquire_managed_oom_connect(m)
            .map_err(|e| log_error_errno!(e, "Failed to acquire varlink connection"))?;
    }
    Ok(())
}

fn acquire_system_context(m: &mut Manager) -> Result {
    m.system_context = oomd_system_context_acquire("/proc/meminfo")
        .map_err(|e| log_error_errno!(e, "Failed to acquire system context"))?;
    Ok(())
}

fn monitor_swap_contexts_handler(m: &mut Manager, s: SourceId) -> Result {
    rearm(m, s, SWAP_INTERVAL_USEC)?;
    acquire_system_context(m)?;

    // No swap has to be freed as long as there is memory.
    let c = m.system_context;
    let threshold = 10000 - m.conf.swap_used_limit_permyriad;
    if !oomd_mem_available_below(&c, threshold) || !oomd_swap_free_below(&c, threshold) {
        return Ok(());
    }
    let usage = format!(
        "used ({}) / total ({}) and swap used ({}) / total ({})",
        c.mem_used, c.mem_total, c.swap_used, c.swap_total
    );
    let limit = format_permyriad_as_percent(m.conf.swap_used_limit_permyriad);
    log_debug!("Memory {usage} is more than {limit}");

    let mut candidates = get_monitored_cgroup_contexts_candidates(&m.monitored_swap);
    let threshold = c.swap_total.wrapping_mul(THRESHOLD_SWAP_USED_PERCENT) / 100;
    let Some(selected) = oomd_select_by_swap_usage(&mut candidates, None, threshold) else {
        log_debug!("No cgroup candidates found for swap-based OOM action");
        return Ok(());
    };
    match oomd_cgroup_kill_mark(m, &selected.path, "memory-used") {
        Ok(true) => {
            log_notice!(
                "Marked {} for killing due to memory {usage} being more than {limit}",
                selected.path
            );
        }
        Ok(false) => (),
        Err(e) => {
            log_error_errno!(e, "Failed to select any cgroups based on swap");
        }
    }
    Ok(())
}

/// Whether the last action was not long enough ago. Forgets about it if it was.
fn in_post_action_delay(start: &mut Usec, usec_now: Usec) -> bool {
    if *start > 0 && usec_add(*start, POST_ACTION_DELAY_USEC) > usec_now {
        return true;
    }
    *start = 0;
    false
}

fn monitor_memory_pressure_contexts_handler(m: &mut Manager, s: SourceId) -> Result {
    let usec_now = m.daemon.event.now(libc::CLOCK_MONOTONIC);
    // Must not be used if they are out of date, so they only go back where they were read again.
    let mut candidates = std::mem::take(&mut m.mem_pressure_candidates);

    rearm(m, s, MEM_PRESSURE_INTERVAL_USEC)?;
    if m.monitored_mem_pressure.is_empty() {
        return Ok(());
    }

    update_monitored_cgroup_contexts(&mut m.monitored_mem_pressure);
    let delay = in_post_action_delay(&mut m.mem_pressure_post_action_delay_start, usec_now);

    let targets = oomd_pressure_above(&mut m.monitored_mem_pressure);
    if targets.is_empty() || delay {
        // Reading all candidates takes time, so do that only if a kill may come up.
        if m.monitored_mem_pressure
            .values()
            .any(|c| c.mem_pressure_limit_hit_start != 0)
        {
            update_monitored_cgroup_contexts_candidates(&m.monitored_mem_pressure, &mut candidates);
            m.mem_pressure_candidates = candidates;
        }
        return Ok(());
    }

    for t in targets {
        // After a kill, processes that did nothing wrong fault their pages in again, which keeps the pressure high.
        // Without reclaim killing more of them would not help.
        if now(libc::CLOCK_MONOTONIC) - t.last_had_mem_reclaim > RECLAIM_DURATION_USEC {
            continue;
        }
        let pressure = format!(
            "{}% > {}% for > {} with reclaim activity",
            format_loadavg(t.memory_pressure.avg10),
            format_loadavg(t.mem_pressure_limit),
            format_timespan(t.mem_pressure_duration_usec, USEC_PER_SEC)
        );
        log_debug!("Memory pressure for {} is {pressure}", t.path);

        update_monitored_cgroup_contexts_candidates(&m.monitored_mem_pressure, &mut candidates);
        let selected = oomd_select_by_pgscan_rate(&mut candidates, &t.path);
        m.mem_pressure_candidates.clone_from(&candidates);
        let Some(selected) = selected else {
            log_debug!(
                "No cgroup candidates found for memory pressure-based OOM action for {}",
                t.path
            );
            continue;
        };

        match oomd_cgroup_kill_mark(m, &selected.path, "memory-pressure") {
            Err(e) => {
                log_error_errno!(
                    e,
                    "Failed to select any cgroups under {} based on pressure, ignoring",
                    t.path
                );
            }
            Ok(false) => (),
            Ok(true) => {
                // One is enough to see whether it helps.
                m.mem_pressure_post_action_delay_start = usec_now;
                log_notice!(
                    "Marked {} for killing due to memory pressure for {} being {pressure}",
                    selected.path,
                    t.path
                );
                return Ok(());
            }
        }
    }
    Ok(())
}

// Rulesets

/// Returns whether anything was done.
fn ruleset_execute_action(
    m: &mut Manager,
    ctx: &OomdCGroupContext,
    rule_name: &str,
    usec_now: Usec,
) -> bool {
    let Some(ruleset) = m.rulesets.get_mut(rule_name) else {
        return false;
    };
    let (action, path) = (ruleset.action, ctx.path.as_str());
    let lasting = if ruleset.lasting_usec > 0 {
        format!(
            " (lasting {})",
            format_timespan(ruleset.lasting_usec, USEC_PER_SEC)
        )
    } else {
        String::new()
    };
    log_notice!(
        "Rule '{rule_name}' conditions met for cgroup {path}{lasting}, taking action {action}"
    );

    let selected = match action {
        OomdAction::All => path.to_owned(),
        OomdAction::ByPgscan => {
            if usec_now.saturating_sub(ctx.last_had_mem_reclaim) > RECLAIM_DURATION_USEC {
                log_debug!("No reclaim activity for {path}, skipping pgscan-based action");
                return false;
            }
            let Some(selected) = oomd_select_by_pgscan_rate(&mut m.rules_candidates, path) else {
                log_debug!("No cgroup candidates found for pgscan-based action for {path}");
                return false;
            };
            selected.path
        }
        OomdAction::BySwap => {
            let swap_total = m.system_context.swap_total;
            if swap_total == 0 {
                if !std::mem::replace(&mut ruleset.warned_no_swap, true) {
                    log_warning!(
                        "Rule '{rule_name}' uses kill-by-swap action but no swap is configured, skipping (further \
                         occurrences suppressed)"
                    );
                }
                return false;
            }
            ruleset.warned_no_swap = false;
            let threshold = swap_total.wrapping_mul(THRESHOLD_SWAP_USED_PERCENT) / 100;
            let Some(selected) =
                oomd_select_by_swap_usage(&mut m.rules_candidates, Some(path), threshold)
            else {
                log_debug!("No cgroup candidates found for swap-based action for {path}");
                return false;
            };
            selected.path
        }
    };
    if let Err(e) = oomd_cgroup_kill_mark(m, &selected, &format!("rule {rule_name}")) {
        let what = if action == OomdAction::All {
            "all processes"
        } else {
            "processes"
        };
        log_notice_errno!(e, "Failed to kill {what} in {selected}");
        return false;
    }
    true
}

/// Whether the conditions are met for long enough.
fn ruleset_check_conditions(
    system_context: &OomdSystemContext,
    ctx: &OomdCGroupContext,
    ruleset: &mut OomdRuleset,
    rule_name: &str,
    usec_now: Usec,
) -> Result<bool> {
    let mut met = true;
    if let Some(above) = ruleset.memory_pressure_above {
        let threshold =
            store_loadavg_fixed_point(above as u64 / 100, above as u64 % 100).map_err(|e| {
                log_debug_errno!(
                    e,
                    "Failed to convert pressure threshold for rule '{rule_name}'"
                )
            })?;
        met = ctx.memory_pressure.avg10 > threshold;
    }
    if let Some(above) = ruleset.swap_above {
        met = met
            && system_context.swap_total != 0
            && oomd_swap_free_below(system_context, 10000 - above);
    }

    let path = &ctx.path;
    if !met {
        if ruleset.start_times.shift_remove(path).is_some() {
            log_debug!(
                "Rule '{rule_name}' conditions no longer met for cgroup {path}, resetting timer"
            );
        }
        return Ok(false);
    }

    let lasting = ruleset.lasting_usec;
    let Some(start) = ruleset.start_times.get(path) else {
        ruleset.start_times.insert(path.clone(), usec_now);
        if lasting != 0 {
            log_debug!(
                "Rule '{rule_name}' conditions met for cgroup {path}, waiting for {}",
                format_timespan(lasting, USEC_PER_SEC)
            );
        }
        return Ok(lasting == 0);
    };
    let duration = usec_now.saturating_sub(*start);
    if duration < lasting {
        log_debug!(
            "Rule '{rule_name}' conditions met for cgroup {path} for {} (need {})",
            format_timespan(duration, USEC_PER_SEC),
            format_timespan(lasting, USEC_PER_SEC)
        );
    }
    Ok(duration >= lasting)
}

fn warn_missing_rulesets(m: &Manager) {
    for ctx in m.monitored_rules.values() {
        for rule in ctx.rules.iter().filter(|r| !m.rulesets.contains_key(*r)) {
            log_warning!(
                "Cgroup {} references undefined ruleset '{rule}', it will be ignored.",
                ctx.path
            );
        }
    }
}

/// Returns whether one of the rules led to an action.
fn process_rules_cgroup_context(m: &mut Manager, ctx: &OomdCGroupContext, usec_now: Usec) -> bool {
    for rule_name in &ctx.rules {
        let Some(ruleset) = m.rulesets.get_mut(rule_name) else {
            continue;
        };
        let met = ruleset_check_conditions(&m.system_context, ctx, ruleset, rule_name, usec_now);
        if met != Ok(true) || !ruleset_execute_action(m, ctx, rule_name, usec_now) {
            continue;
        }
        forget_start_time(m.rulesets.get_mut(rule_name), &ctx.path);
        m.rules_post_action_delay_start = usec_now;
        return true;
    }
    false
}

fn monitor_rules_contexts_handler(m: &mut Manager, s: SourceId) -> Result {
    let usec_now = m.daemon.event.now(libc::CLOCK_MONOTONIC);
    rearm(m, s, RULESETS_INTERVAL_USEC)?;
    if m.monitored_rules.is_empty() {
        return Ok(());
    }

    // The state is kept up to date even while no action is taken.
    let delay = in_post_action_delay(&mut m.rules_post_action_delay_start, usec_now);
    update_monitored_cgroup_contexts(&mut m.monitored_rules);
    if !delay {
        update_monitored_cgroup_contexts_candidates(&m.monitored_rules, &mut m.rules_candidates);
    }
    for ruleset in m.rulesets.values_mut() {
        ruleset
            .start_times
            .retain(|path, _| m.monitored_rules.contains_key(path));
    }
    if delay {
        return Ok(());
    }

    if m.rulesets
        .values()
        .any(|r| r.swap_above.is_some() || r.action == OomdAction::BySwap)
    {
        acquire_system_context(m)?;
    }
    let contexts: Vec<_> = m.monitored_rules.values().cloned().collect();
    // One action at a time.
    let _ = contexts
        .iter()
        .any(|ctx| process_rules_cgroup_context(m, ctx, usec_now));
    Ok(())
}

/// Runs right away, and then whenever the handler wants.
fn add_timer(
    m: &mut Manager,
    handler: fn(&mut Manager, SourceId) -> Result,
    description: &'static str,
) -> Result<SourceId> {
    let event = &mut m.daemon.event;
    let s = event.add_time(
        libc::CLOCK_MONOTONIC,
        0,
        0,
        Rc::new(move |m, s, _| {
            let r = handler(m, s);
            m.daemon.exit_on_failure(r);
            Ok(())
        }),
    )?;
    event.set_enabled(s, Enabled::On)?;
    event.set_description(s, description);
    Ok(s)
}

// Start

fn manager_dispatch_reload_signal(m: &mut Manager) {
    let _ = notify_reloading();
    m.conf.set_defaults();
    manager_parse_config_file(m);
    warn_missing_rulesets(m);
    let _ = sd_notify(false, NOTIFY_READY_MESSAGE);
}

pub fn manager_new() -> Result<Manager> {
    let mut m = Manager {
        daemon: Daemon::new()?,
        dry_run: false,
        conf: Config::new(),
        monitored_swap: CGroupContexts::new(),
        monitored_mem_pressure: CGroupContexts::new(),
        mem_pressure_candidates: CGroupContexts::new(),
        monitored_rules: CGroupContexts::new(),
        rules_candidates: CGroupContexts::new(),
        system_context: OomdSystemContext::default(),
        mem_pressure_post_action_delay_start: 0,
        rules_post_action_delay_start: 0,
        swap_context_event_source: None,
        rules_context_event_source: None,
        varlink_client: None,
        varlink_server: None,
        kill_states: IndexMap::new(),
        rulesets: Rulesets::new(),
    };
    manager_parse_config_file(&mut m);
    m.daemon.set_watchdog();
    add_signal(
        &mut m.daemon.event,
        libc::SIGHUP,
        Rc::new(|m, _| manager_dispatch_reload_signal(m)),
    )?;
    set_signal_exit(&mut m)?;
    Ok(m)
}

fn manager_connect_bus(m: &mut Manager) -> Result {
    let bus = bus_open_system_watch_bind_with_description(Some("bus-api-oom"))
        .map_err(|e| log_error_errno!(e, "Failed to connect to bus"))?;
    let objects = m.daemon.bus_event.objects.clone();
    BUS_OBJECTS
        .iter()
        .try_for_each(|i| bus_add_implementation(&objects, i, &()))?;
    bus_attach_event(m, &bus, 0)
        .map_err(|e| log_error_errno!(e, "Failed to attach bus to event loop"))?;
    bus_request_name_async(m, &bus, "org.freedesktop.oom1", 0)
        .map_err(|e| log_error_errno!(e, "Failed to request name"))
}

const VARLINK_METHODS: &[(&str, MethodFn<Manager, sd_daemon_shared::LinkState<()>>)] = &[
    (
        "io.systemd.oom.ReportManagedOOMCGroups",
        process_managed_oom_request,
    ),
    ("io.systemd.service.Ping", varlink_method_ping),
    (
        "io.systemd.service.SetLogLevel",
        varlink_method_set_log_level,
    ),
    (
        "io.systemd.service.GetLogLevel",
        varlink_method_get_log_level,
    ),
    (
        "io.systemd.service.GetEnvironment",
        varlink_method_get_environment,
    ),
];

fn manager_varlink_init(m: &mut Manager, fd: Option<OwnedFd>) -> Result {
    let server = varlink_server_new(ServerFlags::ACCOUNT_UID | ServerFlags::INHERIT_USERDATA);
    server
        .add_interface_many(&[
            &VL_INTERFACE_IO_SYSTEMD_OOM,
            &VL_INTERFACE_IO_SYSTEMD_SERVICE,
        ])
        .map_err(|e| log_error_errno!(e, "Failed to add Varlink interfaces to varlink server"))?;
    server
        .bind_method_many(VARLINK_METHODS)
        .map_err(|e| log_error_errno!(e, "Failed to register varlink methods"))?;
    match fd {
        Some(fd) => server.listen_fd(fd),
        None => server.listen_address(VARLINK_PATH_MANAGED_OOM_USER, 0o666),
    }
    .map_err(|e| {
        log_error_errno!(
            e,
            "Failed to bind to varlink socket {VARLINK_PATH_MANAGED_OOM_USER}"
        )
    })?;

    let mut attached = AttachedServer::new(server, 0, None);
    attached
        .watch_sockets(&mut m.daemon.event)
        .map_err(|e| log_error_errno!(e, "Failed to attach varlink connection to event loop"))?;
    log_debug!("Initialized systemd-oomd varlink server");
    m.varlink_server = Some(attached);
    Ok(())
}

pub fn manager_start(m: &mut Manager, dry_run: bool, fd: Option<OwnedFd>) -> Result {
    m.dry_run = dry_run;
    manager_connect_bus(m)?;
    acquire_managed_oom_connect(m)?;
    manager_varlink_init(m, fd)?;

    add_timer(
        m,
        monitor_memory_pressure_contexts_handler,
        "oomd-memory-pressure-timer",
    )?;
    // The others only run while there is something to monitor.
    for (handler, description) in [
        (
            monitor_swap_contexts_handler as fn(&mut Manager, SourceId) -> Result,
            "oomd-swap-timer",
        ),
        (monitor_rules_contexts_handler, "oomd-rules-timer"),
    ] {
        let s = add_timer(m, handler, description)?;
        m.daemon.event.set_enabled(s, Enabled::Off)?;
        if description == "oomd-swap-timer" {
            m.swap_context_event_source = Some(s);
        } else {
            m.rules_context_event_source = Some(s);
        }
    }
    Ok(())
}

pub fn manager_get_dump_string(m: &mut Manager) -> String {
    match oomd_system_context_acquire("/proc/meminfo") {
        Ok(c) => m.system_context = c,
        Err(e) => {
            log_debug_errno!(e, "Failed to acquire system context, ignoring");
        }
    }
    let mut s = format!(
        "Dry Run: {}\nSwap Used Limit: {}\nDefault Memory Pressure Limit: {}%\nDefault Memory Pressure Duration: {}\n\
         System Context:\n",
        if m.dry_run { "yes" } else { "no" },
        format_permyriad_as_percent(m.conf.swap_used_limit_permyriad),
        format_loadavg(m.conf.default_mem_pressure_limit),
        format_timespan(m.conf.default_mem_pressure_duration_usec, USEC_PER_SEC)
    );
    s += &oomd_dump_system_context(&m.system_context, "\t");

    let sorted = |h: &CGroupContexts| {
        let mut l: Vec<_> = h.values().cloned().collect();
        l.sort_by(|a, b| path_compare(&a.path, &b.path));
        l
    };
    s += "Swap Monitored CGroups:\n";
    for c in sorted(&m.monitored_swap) {
        s += &oomd_dump_swap_cgroup_context(&c, "\t");
    }
    s += "Memory Pressure Monitored CGroups:\n";
    for c in sorted(&m.monitored_mem_pressure) {
        s += &oomd_dump_memory_pressure_cgroup_context(&c, "\t");
    }
    s
}
