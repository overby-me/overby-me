//! `src/oom/oomd-util.c`: how much memory cgroups use, which one to kill, and how.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::BufReader;
use std::rc::Rc;
use std::sync::Once;

use indexmap::IndexMap;
use sd_basic::cgroup_util::{
    CGroupFlags, cg_get_attribute_as_uint64, cg_get_keyed_attribute_uint64, cg_get_owner,
    cg_get_path, cg_get_xattr, cg_get_xattr_bool, cg_kill, cg_kill_kernel_sigkill_count,
    cg_kill_recursive, cg_pid_get_path, cg_set_xattr,
};
use sd_basic::errno::{errno_is_xattr_absent, errno_of};
use sd_basic::fileio::{LONG_LINE_MAX, read_line};
use sd_basic::format_util::format_bytes;
use sd_basic::parse_util::{LoadAvg, loadavg_decimal_side, loadavg_int_side, safe_atou64};
use sd_basic::path_util::{path_join, path_startswith};
use sd_basic::pidref::PidRef;
use sd_basic::procfs_util::{convert_meminfo_value_to_uint64_bytes, procfs_memory_get_used};
use sd_basic::psi_util::{PressureType, ResourcePressure, read_resource_pressure};
use sd_basic::signal_util::signal_to_string;
use sd_basic::time::{USEC_PER_SEC, Usec, format_timespan, now};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_info, log_warning, log_warning_errno,
};
use sd_daemon_shared::AttachedClient;
use sd_varlink::json::Builder;
use sd_varlink::{Reply, Varlink};

use crate::oomd_manager::Manager;

/// How many of the best candidates are logged if none of them was chosen.
const DUMP_ON_KILL_COUNT: usize = 10;

const VARLINK_DIR_OOMD_PREKILL_HOOK: &str = "/run/systemd/oomd.prekill.hook/";

/// The last ones are killed last.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum ManagedOomPreference {
    #[default]
    None,
    Avoid,
    /// Never.
    Omit,
}

#[derive(Clone, Debug, Default)]
pub struct OomdCGroupContext {
    pub path: String,
    pub memory_pressure: ResourcePressure,
    pub current_memory_usage: u64,
    pub memory_min: u64,
    pub memory_low: u64,
    pub swap_usage: u64,
    pub last_pgscan: u64,
    pub pgscan: u64,
    pub preference: ManagedOomPreference,

    // These are only used if the cgroup itself is monitored.
    pub mem_pressure_limit: LoadAvg,
    pub mem_pressure_limit_hit_start: Usec,
    pub last_had_mem_reclaim: Usec,
    pub mem_pressure_duration_usec: Usec,
    pub rules: Vec<String>,
}

/// By path.
pub type CGroupContexts = IndexMap<String, OomdCGroupContext>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OomdSystemContext {
    pub mem_total: u64,
    pub mem_used: u64,
    pub swap_total: u64,
    pub swap_used: u64,
}

/// A cgroup that will be killed once everybody who wanted to know that has answered.
pub struct OomdKillState {
    reason: String,
    links: Vec<AttachedClient>,
}

pub fn empty_to_root(path: &str) -> &str {
    if path.is_empty() { "/" } else { path }
}

fn increment_oomd_xattr(path: &str, xattr: &str, num_procs_killed: u64) -> Result {
    let value = match cg_get_xattr(path, xattr) {
        Ok(value) => String::from_utf8(value).ok().ok_or(Errno::EINVAL)?,
        Err(e) if errno_is_xattr_absent(e) => String::new(),
        Err(e) => return Err(e),
    };
    let curr_count = if value.is_empty() {
        0
    } else {
        safe_atou64(&value)?
    };
    let count = curr_count
        .checked_add(num_procs_killed)
        .ok_or(Errno::EOVERFLOW)?;
    cg_set_xattr(path, xattr, count.to_string(), 0)
}

/// Those that were above their limit for as long as they are allowed to be.
pub fn oomd_pressure_above(h: &mut CGroupContexts) -> Vec<OomdCGroupContext> {
    let mut targets = Vec::new();
    for ctx in h.values_mut() {
        if ctx.memory_pressure.avg10 > ctx.mem_pressure_limit {
            let n = now(libc::CLOCK_MONOTONIC);
            if ctx.mem_pressure_limit_hit_start == 0 {
                ctx.mem_pressure_limit_hit_start = n;
            }
            if n - ctx.mem_pressure_limit_hit_start >= ctx.mem_pressure_duration_usec {
                targets.push(ctx.clone());
            }
        } else {
            ctx.mem_pressure_limit_hit_start = 0;
        }
    }
    targets
}

pub fn oomd_pgscan_rate(c: &OomdCGroupContext) -> u64 {
    // The cgroup may have been removed and created again under the same name.
    c.pgscan.checked_sub(c.last_pgscan).unwrap_or_else(|| {
        log_debug!(
            "Last pgscan {} greater than current pgscan {} for {}. Using last pgscan of zero.",
            c.last_pgscan,
            c.pgscan,
            c.path
        );
        c.pgscan
    })
}

pub fn oomd_mem_available_below(ctx: &OomdSystemContext, threshold_permyriad: i32) -> bool {
    let mem_threshold = ctx.mem_total.wrapping_mul(threshold_permyriad as u64) / 10000;
    ctx.mem_total.saturating_sub(ctx.mem_used) < mem_threshold
}

pub fn oomd_swap_free_below(ctx: &OomdSystemContext, threshold_permyriad: i32) -> bool {
    let swap_threshold = ctx.swap_total.wrapping_mul(threshold_permyriad as u64) / 10000;
    ctx.swap_total - ctx.swap_used < swap_threshold
}

/// Reads the preference from the extended attributes. They only count if root set them, or the user to whom `prefix`
/// belongs.
fn oomd_fetch_cgroup_oom_preference(ctx: &mut OomdCGroupContext, prefix: Option<&str>) -> Result {
    let prefix = empty_to_root(prefix.unwrap_or(""));
    if path_startswith(&ctx.path, prefix).is_none() {
        log_debug!("{} is not a descendant of {prefix}", ctx.path);
        return Err(Errno::EINVAL);
    }

    let owner = |path: &str| {
        cg_get_owner(path).map_err(|e| log_debug_errno!(e, "Failed to get owner/group from {path}"))
    };
    let uid = owner(&ctx.path)?;
    if uid != 0 && uid != owner(prefix)? {
        ctx.preference = ManagedOomPreference::None;
        return Ok(());
    }

    // Omit is the stronger one.
    let attributes = [
        ("user.oomd_avoid", ManagedOomPreference::Avoid),
        ("user.oomd_omit", ManagedOomPreference::Omit),
    ];
    for (xattr, preference) in attributes {
        match cg_get_xattr_bool(&ctx.path, xattr) {
            Ok(true) => ctx.preference = preference,
            Ok(false) => (),
            Err(e) if errno_is_xattr_absent(e) => (),
            Err(e) => drop(log_debug_errno!(e, "Failed to get xattr {xattr}, ignoring")),
        }
    }
    Ok(())
}

pub type OomdCompare = fn(&OomdCGroupContext, &OomdCGroupContext) -> Ordering;

pub fn compare_pgscan_rate_and_memory_usage(
    a: &OomdCGroupContext,
    b: &OomdCGroupContext,
) -> Ordering {
    a.preference
        .cmp(&b.preference)
        .then_with(|| oomd_pgscan_rate(b).cmp(&oomd_pgscan_rate(a)))
        .then_with(|| b.current_memory_usage.cmp(&a.current_memory_usage))
}

pub fn compare_swap_usage(a: &OomdCGroupContext, b: &OomdCGroupContext) -> Ordering {
    a.preference
        .cmp(&b.preference)
        .then_with(|| b.swap_usage.cmp(&a.swap_usage))
}

/// Those at or below `prefix` that may be killed, the best candidate first.
fn oomd_sort_cgroup_contexts(
    h: &mut CGroupContexts,
    compare: OomdCompare,
    prefix: Option<&str>,
) -> Vec<OomdCGroupContext> {
    let mut sorted = Vec::new();
    for item in h.values_mut() {
        if prefix.is_some_and(|prefix| path_startswith(&item.path, prefix).is_none()) {
            continue;
        }
        let _ = oomd_fetch_cgroup_oom_preference(item, prefix);
        if item.preference != ManagedOomPreference::Omit {
            sorted.push(item.clone());
        }
    }
    sorted.sort_by(compare);
    sorted
}

fn log_kill(pid: &PidRef, sig: i32) -> bool {
    log_debug!(
        "oomd attempting to kill {} with {}",
        pid.pid,
        signal_to_string(sig)
    );
    false
}

/// Returns whether any process was killed.
fn oomd_cgroup_kill(m: Option<&Manager>, path: &str, recurse: bool, reason: &str) -> Result<bool> {
    match cg_pid_get_path(std::process::id() as libc::pid_t) {
        Ok(own) if own == path => {
            log_debug!("Skipping own cgroup '{path}'");
            return Ok(false);
        }
        Ok(_) => (),
        Err(e) => drop(log_debug_errno!(
            e,
            "Failed to get cgroup path for self, ignoring"
        )),
    }

    // Before the kill, so that whoever hears of the end of the processes finds it.
    if let Err(e) = increment_oomd_xattr(path, "user.oomd_ooms", 1) {
        log_debug_errno!(e, "Failed to set user.oomd_ooms before kill");
    }

    let count = |kill: fn(&str, &mut HashSet<libc::pid_t>) -> Result<bool>| {
        let mut pids_killed = HashSet::new();
        kill(path, &mut pids_killed).map(|_| Some(pids_killed.len() as u64))
    };
    let r = if recurse {
        match cg_kill_kernel_sigkill_count(path) {
            Err(Errno::EOPNOTSUPP) => count(|path, pids| {
                cg_kill_recursive(
                    path,
                    libc::SIGKILL,
                    CGroupFlags::IGNORE_SELF,
                    Some(pids),
                    Some(&mut log_kill),
                )
            }),
            r => r,
        }
    } else {
        count(|path, pids| {
            cg_kill(
                path,
                libc::SIGKILL,
                CGroupFlags::IGNORE_SELF,
                Some(pids),
                Some(&mut log_kill),
            )
        })
    };
    let n_pids_killed = match r {
        Ok(n) => n,
        // The cgroup may be gone by now.
        Err(e @ (Errno::ENOENT | Errno::ENODEV)) => {
            log_debug_errno!(
                e,
                "Error when sending SIGKILL to processes in cgroup path {path}, ignoring"
            );
            None
        }
        Err(e) => return Err(e),
    };

    match n_pids_killed {
        Some(0) => log_debug!("Nothing killed when attempting to kill {path}"),
        Some(n) => {
            if let Err(e) = increment_oomd_xattr(path, "user.oomd_kill", n) {
                log_debug_errno!(e, "Failed to set user.oomd_kill on kill, ignoring");
            }
        }
        None => (),
    }

    if let Some(bus) = m.and_then(|m| m.daemon.bus()) {
        let (object, interface) = ("/org/freedesktop/oom1", "org.freedesktop.oom1.Manager");
        let _ = bus.emit_signal(object, interface, "Killed", &(path, reason));
    }
    Ok(n_pids_killed.is_some_and(|n| n > 0))
}

/// Kills the cgroup, unless somebody is still to answer.
fn oomd_kill_state_remove(m: &mut Manager, path: &str) {
    if m.kill_states
        .get(path)
        .is_none_or(|ks| !ks.links.is_empty())
    {
        return;
    }
    if let Some(ks) = m.kill_states.shift_remove(path)
        && let Err(e) = oomd_cgroup_kill(Some(m), path, true, &ks.reason)
    {
        log_debug_errno!(e, "Failed to kill cgroup '{path}', ignoring");
    }
}

fn prekill_callback(m: &mut Manager, link: &AttachedClient, path: &str, reply: Reply) {
    match reply.error_id {
        Some(e) => log_warning!("oomd prekill hook for {path} returned error: {e}"),
        None => log_info!("oomd prekill hook finished for cgroup {path}"),
    }
    link.close(m);
    if let Some(ks) = m.kill_states.get_mut(path) {
        ks.links.retain(|l| !l.is_same(link));
    }
    oomd_kill_state_remove(m, path);
}

fn send_prekill_message(m: &mut Manager, basename: &str, path: &str) -> Result {
    log_info!("Invoking oomd prekill hook {basename} for cgroup {path}");
    let hook_path = path_join(&[VARLINK_DIR_OOMD_PREKILL_HOOK, basename]);
    let mut link = match Varlink::connect_address(&hook_path) {
        Ok(link) => link,
        Err(e) => {
            log_debug_errno!(
                e,
                "Socket '{hook_path}' is not connectible, probably stale, ignoring"
            );
            return Ok(());
        }
    };
    link.set_description("oomd prekill hook");
    link.set_relative_timeout(m.conf.prekill_timeout);
    link.invoke(
        "io.systemd.oom.Prekill.Notify",
        Builder::new().string("cgroup", path),
    )
    .map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to call varlink method io.systemd.oom.Prekill.Notify"
        )
    })?;

    let cgroup = path.to_owned();
    let reply = Rc::new(move |m: &mut Manager, link: &AttachedClient, reply| {
        prekill_callback(m, link, &cgroup, reply)
    });
    let link = AttachedClient::attach(m, link, 0, reply)
        .map_err(|e| log_debug_errno!(e, "Failed to attach varlink to event loop"))?;
    if let Some(ks) = m.kill_states.get_mut(path) {
        ks.links.push(link);
    }
    Ok(())
}

/// Tells everybody who has a socket in the directory. The answers are waited for, but not for long.
fn oomd_prekill_hook(m: &mut Manager, path: &str) -> Result {
    if m.conf.prekill_timeout == 0 {
        log_debug!("Zero oomd prekill timeout configured, skipping prekill hooks.");
        return Ok(());
    }

    let dir = VARLINK_DIR_OOMD_PREKILL_HOOK;
    let d = match std::fs::read_dir(dir).map_err(|e| errno_of(&e)) {
        Ok(d) => d,
        Err(Errno::ENOENT) => {
            log_debug!("No prekill varlink socket directory {dir}, ignoring.");
            return Ok(());
        }
        Err(e) => {
            return Err(log_debug_errno!(
                e,
                "Failed to open prekill varlink socket directory {dir}"
            ));
        }
    };
    for de in d {
        let de = de.map_err(|e| errno_of(&e))?;
        let is_socket = de
            .file_type()
            .is_ok_and(|t| std::os::unix::fs::FileTypeExt::is_socket(&t));
        let Some(name) = de
            .file_name()
            .to_str()
            .filter(|_| is_socket)
            .map(String::from)
        else {
            continue;
        };
        if let Err(e) = send_prekill_message(m, &name, path) {
            log_warning_errno!(
                e,
                "Failed to send oomd prekill message to {name} for cgroup {path}, ignoring"
            );
        }
    }
    Ok(())
}

/// Kills the cgroup and all below it, as soon as the hooks are done. False if that was decided earlier already.
pub fn oomd_cgroup_kill_mark(m: &mut Manager, path: &str, reason: &str) -> Result<bool> {
    if m.dry_run {
        let cg_path = cg_get_path(path, None);
        log_info!("oomd dry-run: Would have tried to kill {cg_path} and all its descendants");
        return Ok(false);
    }
    if m.kill_states.contains_key(path) {
        return Ok(false);
    }
    m.kill_states.insert(
        path.into(),
        OomdKillState {
            reason: reason.into(),
            links: Vec::new(),
        },
    );
    if let Err(e) = oomd_prekill_hook(m, path) {
        log_warning_errno!(e, "oomd prekill hook failed for {path}, ignoring");
    }
    oomd_kill_state_remove(m, path);
    Ok(true)
}

fn dump_kill_candidates(
    sorted: &[OomdCGroupContext],
    selected: Option<usize>,
    dump: fn(&OomdCGroupContext, &str) -> String,
) {
    let n = if selected.is_some() {
        sorted.len()
    } else {
        sorted.len().min(DUMP_ON_KILL_COUNT)
    };
    let mut text = format!("Considered {n} cgroups for killing, top candidates were:\n");
    let shown = selected.map_or(n, |i| i + 1);
    for c in &sorted[..shown] {
        text += &dump(c, "\t");
    }
    for line in text.lines() {
        log_info!("{line}");
    }
}

/// The first one that `is_candidate`, and that can be killed. All before it are logged.
fn select(
    sorted: Vec<OomdCGroupContext>,
    is_candidate: impl Fn(&OomdCGroupContext) -> bool,
    dump: fn(&OomdCGroupContext, &str) -> String,
) -> Option<OomdCGroupContext> {
    let selected = sorted.iter().position(|c| {
        // Signal 0 tells whether we can kill all of them.
        is_candidate(c)
            && cg_kill_recursive(&c.path, 0, CGroupFlags::IGNORE_SELF, None, None).is_ok()
    });
    dump_kill_candidates(&sorted, selected, dump);
    selected.and_then(|i| sorted.into_iter().nth(i))
}

pub fn oomd_select_by_pgscan_rate(
    h: &mut CGroupContexts,
    prefix: &str,
) -> Option<OomdCGroupContext> {
    select(
        oomd_sort_cgroup_contexts(h, compare_pgscan_rate_and_memory_usage, Some(prefix)),
        // Go on after one that uses nothing, as there can be some with the preference "avoid" at the end.
        |c| c.pgscan != 0 || c.current_memory_usage != 0,
        oomd_dump_memory_pressure_cgroup_context,
    )
}

pub fn oomd_select_by_swap_usage(
    h: &mut CGroupContexts,
    prefix: Option<&str>,
    threshold_usage: u64,
) -> Option<OomdCGroupContext> {
    select(
        oomd_sort_cgroup_contexts(h, compare_swap_usage, prefix),
        |c| c.swap_usage > threshold_usage,
        oomd_dump_swap_cgroup_context,
    )
}

fn oomd_cgroup_context_acquire(path: &str) -> Result<OomdCGroupContext> {
    let mut ctx = OomdCGroupContext {
        path: empty_to_root(path).into(),
        ..Default::default()
    };

    let p = cg_get_path(path, Some("memory.pressure"));
    ctx.memory_pressure = read_resource_pressure(&p, PressureType::Full)
        .map_err(|e| log_debug_errno!(e, "Error parsing memory pressure from {p}"))?;

    if ctx.path == "/" {
        ctx.current_memory_usage = procfs_memory_get_used()
            .map_err(|e| log_debug_errno!(e, "Error getting memory used from procfs"))?;
        return Ok(ctx);
    }
    let get = |attribute: &str| cg_get_attribute_as_uint64(path, attribute);
    let failed = |attribute: &'static str| {
        move |e: Errno| log_debug_errno!(e, "Error getting {attribute} from {path}")
    };
    ctx.current_memory_usage = get("memory.current").map_err(failed("memory.current"))?;
    ctx.memory_min = get("memory.min").map_err(failed("memory.min"))?;
    ctx.memory_low = get("memory.low").map_err(failed("memory.low"))?;
    ctx.swap_usage = match get("memory.swap.current") {
        Err(Errno::ENODATA) => {
            static ONCE: Once = Once::new();
            ONCE.call_once(|| {
                log_warning!(
                    "No kernel support for memory.swap.current from {path} (try boot param swapaccount=1), ignoring."
                );
            });
            0
        }
        r => r.map_err(failed("memory.swap.current"))?,
    };
    ctx.pgscan = cg_get_keyed_attribute_uint64(path, "memory.stat", "pgscan")
        .map_err(|e| log_debug_errno!(e, "Error getting pgscan from memory.stat under {path}"))?;
    Ok(ctx)
}

pub fn oomd_system_context_acquire(proc_meminfo_path: &str) -> Result<OomdSystemContext> {
    let f = std::fs::File::open(proc_meminfo_path).map_err(|e| errno_of(&e))?;
    let mut f = BufReader::new(f);

    let names = ["MemTotal:", "MemAvailable:", "SwapTotal:", "SwapFree:"];
    let mut values = [None; 4];
    let [mem_total, mem_available, swap_total, swap_free] = loop {
        if let [Some(a), Some(b), Some(c), Some(d)] = values {
            break [a, b, c, d];
        }
        let line = read_line(&mut f, LONG_LINE_MAX)?.ok_or(Errno::EINVAL)?;
        if let Some((i, word)) = names
            .iter()
            .enumerate()
            .find_map(|(i, name)| Some((i, line.strip_prefix(name)?)))
        {
            values[i] = Some(convert_meminfo_value_to_uint64_bytes(word).map_err(|e| {
                log_debug_errno!(
                    e,
                    "Error converting '{line}' from {proc_meminfo_path} to uint64_t"
                )
            })?);
        }
    };

    if mem_available > mem_total {
        log_debug!("MemAvailable ({mem_available}) cannot be greater than MemTotal ({mem_total})");
        return Err(Errno::EINVAL);
    }
    if swap_free > swap_total {
        log_debug!("SwapFree ({swap_free}) cannot be greater than SwapTotal ({swap_total})");
        return Err(Errno::EINVAL);
    }
    Ok(OomdSystemContext {
        mem_total,
        mem_used: mem_total - mem_available,
        swap_total,
        swap_used: swap_total - swap_free,
    })
}

/// Takes over what was not read from the kernel. With reclaim since then, that is as of now.
fn inherit(ctx: &mut OomdCGroupContext, old: Option<&OomdCGroupContext>) {
    if let Some(old) = old {
        ctx.last_pgscan = old.pgscan;
        ctx.mem_pressure_limit = old.mem_pressure_limit;
        ctx.mem_pressure_limit_hit_start = old.mem_pressure_limit_hit_start;
        ctx.mem_pressure_duration_usec = old.mem_pressure_duration_usec;
        ctx.last_had_mem_reclaim = old.last_had_mem_reclaim;
    }
}

fn update_mem_reclaim(ctx: &mut OomdCGroupContext) {
    if oomd_pgscan_rate(ctx) > 0 {
        ctx.last_had_mem_reclaim = now(libc::CLOCK_MONOTONIC);
    }
}

/// Reads the state of a cgroup and adds it to `new`, with the settings of the one in `old`. EEXIST if it is in `new`
/// already.
pub fn oomd_insert_cgroup_context(
    old: Option<&CGroupContexts>,
    new: &mut CGroupContexts,
    path: &str,
) -> Result {
    let path = empty_to_root(path);
    let mut ctx = oomd_cgroup_context_acquire(path)
        .map_err(|e| log_debug_errno!(e, "Failed to get OomdCGroupContext for {path}"))?;
    let old = old.and_then(|old| old.get(path));
    inherit(&mut ctx, old);
    ctx.rules = old.map_or_else(Vec::new, |old| old.rules.clone());
    update_mem_reclaim(&mut ctx);

    if new.contains_key(path) {
        return Err(Errno::EEXIST);
    }
    new.insert(path.into(), ctx);
    Ok(())
}

pub fn oomd_update_cgroup_contexts_between_hashmaps(
    old: &CGroupContexts,
    current: &mut CGroupContexts,
) {
    for ctx in current.values_mut() {
        if let Some(old) = old.get(&ctx.path) {
            inherit(ctx, Some(old));
            update_mem_reclaim(ctx);
        }
    }
}

fn format_cgroup_protection(t: u64) -> String {
    if t == u64::MAX {
        "infinity".into()
    } else {
        format_bytes(t)
    }
}

/// A load average or pressure in percent.
pub fn format_loadavg(x: LoadAvg) -> String {
    format!("{}.{:02}", loadavg_int_side(x), loadavg_decimal_side(x))
}

pub fn oomd_dump_swap_cgroup_context(ctx: &OomdCGroupContext, prefix: &str) -> String {
    let usage = if ctx.path == "/" {
        "(see System Context)".into()
    } else {
        format_bytes(ctx.swap_usage)
    };
    format!(
        "{prefix}Path: {}\n{prefix}\tSwap Usage: {usage}\n",
        ctx.path
    )
}

pub fn oomd_dump_memory_pressure_cgroup_context(ctx: &OomdCGroupContext, prefix: &str) -> String {
    let p = &ctx.memory_pressure;
    let mut s = format!(
        "{prefix}Path: {}\n\
         {prefix}\tMemory Pressure Limit: {}%\n\
         {prefix}\tMemory Pressure Duration: {}\n\
         {prefix}\tPressure: Avg10: {}, Avg60: {}, Avg300: {}, Total: {}\n\
         {prefix}\tCurrent Memory Usage: {}\n",
        ctx.path,
        format_loadavg(ctx.mem_pressure_limit),
        format_timespan(ctx.mem_pressure_duration_usec, USEC_PER_SEC),
        format_loadavg(p.avg10),
        format_loadavg(p.avg60),
        format_loadavg(p.avg300),
        format_timespan(p.total, USEC_PER_SEC),
        format_bytes(ctx.current_memory_usage),
    );
    if ctx.path != "/" {
        let _ = write!(
            s,
            "{prefix}\tMemory Min: {}\n\
             {prefix}\tMemory Low: {}\n\
             {prefix}\tPgscan: {}\n\
             {prefix}\tLast Pgscan: {}\n",
            format_cgroup_protection(ctx.memory_min),
            format_cgroup_protection(ctx.memory_low),
            ctx.pgscan,
            ctx.last_pgscan
        );
    }
    s
}

pub fn oomd_dump_system_context(ctx: &OomdSystemContext, prefix: &str) -> String {
    format!(
        "{prefix}Memory: Used: {}, Total: {}\n{prefix}Swap: Used: {}, Total: {}\n",
        format_bytes(ctx.mem_used),
        format_bytes(ctx.mem_total),
        format_bytes(ctx.swap_used),
        format_bytes(ctx.swap_total)
    )
}

/// From upstream's test-oomd-util.c, without the tests that create cgroups.
#[cfg(test)]
mod tests {
    use super::*;
    use sd_basic::parse_util::store_loadavg_fixed_point;

    fn contexts(l: impl IntoIterator<Item = OomdCGroupContext>) -> CGroupContexts {
        l.into_iter().map(|c| (c.path.clone(), c)).collect()
    }

    #[test]
    fn update_cgroup_contexts_between_hashmaps() {
        let ctx = |path: &str, pgscan| OomdCGroupContext {
            path: path.into(),
            pgscan,
            ..Default::default()
        };
        let old = contexts([
            OomdCGroupContext {
                mem_pressure_limit: 5,
                mem_pressure_limit_hit_start: 777,
                mem_pressure_duration_usec: 111,
                last_had_mem_reclaim: 888,
                ..ctx("/0.slice", 57)
            },
            OomdCGroupContext {
                mem_pressure_limit: 6,
                mem_pressure_limit_hit_start: 888,
                mem_pressure_duration_usec: 222,
                last_had_mem_reclaim: 888,
                ..ctx("/1.slice", 42)
            },
        ]);
        let mut new = contexts([ctx("/0.slice", 57), ctx("/1.slice", 101)]);

        oomd_update_cgroup_contexts_between_hashmaps(&old, &mut new);
        for (path, o) in &old {
            let n = &new[path];
            assert_eq!(o.pgscan, n.last_pgscan);
            assert_eq!(o.mem_pressure_limit, n.mem_pressure_limit);
            assert_eq!(
                o.mem_pressure_limit_hit_start,
                n.mem_pressure_limit_hit_start
            );
            assert_eq!(o.mem_pressure_duration_usec, n.mem_pressure_duration_usec);
        }
        assert_eq!(
            old["/0.slice"].last_had_mem_reclaim,
            new["/0.slice"].last_had_mem_reclaim
        );
        assert!(old["/1.slice"].last_had_mem_reclaim < new["/1.slice"].last_had_mem_reclaim);
    }

    #[test]
    fn system_context_acquire() {
        let path = std::env::temp_dir().join(format!("oomdgetsysctxtest.{}", std::process::id()));
        let path = path.to_str().unwrap();
        let acquire = |text: &str| {
            std::fs::write(path, text).unwrap();
            oomd_system_context_acquire(path)
        };
        assert_eq!(
            oomd_system_context_acquire("/verylikelynonexistentpath"),
            Err(Errno::ENOENT)
        );
        assert_eq!(acquire(""), Err(Errno::EINVAL));
        assert_eq!(
            acquire("some\nwords\nacross\nmultiple\nlines"),
            Err(Errno::EINVAL)
        );
        assert_eq!(
            acquire(
                "MemTotal:       32495256 kB trailing\nMemFree:         9880512 kB data\n\
                 SwapTotal:       8388604 kB is\nSwapFree:           7604 kB bad\n"
            ),
            Err(Errno::EINVAL)
        );
        let r = acquire(
            "MemTotal:       32495256 kB\nMemFree:         9880512 kB\nMemAvailable:   21777088 kB\n\
             Buffers:            5968 kB\nCached:         14344796 kB\nUnevictable:      740004 kB\n\
             Mlocked:            4484 kB\nSwapTotal:       8388604 kB\nSwapFree:           7604 kB\n",
        );
        std::fs::remove_file(path).unwrap();
        assert_eq!(
            r,
            Ok(OomdSystemContext {
                mem_total: 33275142144,
                mem_used: 10975404032,
                swap_total: 8589930496,
                swap_used: 8582144000,
            })
        );
    }

    #[test]
    fn pressure_above() {
        let ctx = |path: &str, i, f| {
            let avg = store_loadavg_fixed_point(i, f).unwrap();
            OomdCGroupContext {
                path: path.into(),
                memory_pressure: ResourcePressure {
                    avg10: avg,
                    avg60: avg,
                    avg300: avg,
                    total: 0,
                },
                mem_pressure_limit: store_loadavg_fixed_point(80, 0).unwrap(),
                ..Default::default()
            }
        };
        let paths = |h: &mut CGroupContexts| {
            oomd_pressure_above(h)
                .into_iter()
                .map(|c| c.path)
                .collect::<Vec<_>>()
        };

        // High memory pressure
        let mut h = contexts([ctx("/herp.slice", 99, 99)]);
        assert_eq!(paths(&mut h), ["/herp.slice"]);
        assert!(h["/herp.slice"].mem_pressure_limit_hit_start > 0);

        // Low memory pressure
        let mut h = contexts([ctx("/derp.slice", 1, 11)]);
        assert!(paths(&mut h).is_empty());
        assert_eq!(h["/derp.slice"].mem_pressure_limit_hit_start, 0);

        // Both
        let mut h = contexts([ctx("/herp.slice", 99, 99), ctx("/derp.slice", 1, 11)]);
        assert_eq!(paths(&mut h), ["/herp.slice"]);
        assert!(h["/herp.slice"].mem_pressure_limit_hit_start > 0);
        assert_eq!(h["/derp.slice"].mem_pressure_limit_hit_start, 0);
    }

    #[test]
    fn mem_and_swap_free_below() {
        let ctx =
            |mem_total: u64, mem_used: u64, swap_total: u64, swap_used: u64| OomdSystemContext {
                mem_total: mem_total * 1024,
                mem_used: mem_used * 1024,
                swap_total: swap_total * 1024,
                swap_used: swap_used * 1024,
            };
        let c = ctx(20971512, 3310136, 20971512, 20971440);
        assert!(!oomd_mem_available_below(&c, 2000) && oomd_swap_free_below(&c, 2000));
        let c = ctx(20971512, 20971440, 20971512, 3310136);
        assert!(oomd_mem_available_below(&c, 2000) && !oomd_swap_free_below(&c, 2000));
        let c = ctx(0, 0, 0, 0);
        assert!(!oomd_mem_available_below(&c, 2000) && !oomd_swap_free_below(&c, 2000));
    }

    #[test]
    fn sort_cgroups() {
        let ctx =
            |path: &str, swap_usage, last_pgscan, pgscan, current_memory_usage, preference| {
                OomdCGroupContext {
                    path: path.into(),
                    swap_usage,
                    last_pgscan,
                    pgscan,
                    current_memory_usage,
                    preference,
                    ..Default::default()
                }
            };
        use ManagedOomPreference::{Avoid, None as N, Omit};
        let mut h = contexts([
            ctx("/herp.slice", 20, 0, 33, 10, N),
            ctx("/herp.slice/derp.scope", 60, 33, 1, 20, N),
            ctx("/herp.slice/derp.scope/sheep.service", 40, 1, 33, 40, N),
            ctx("/zupa.slice", 10, 33, 2, 10, N),
            ctx("/boop.slice", 11, 33, 33, 10, N),
            ctx("/omitted.slice", 90, 0, u64::MAX, 0, Omit),
            ctx("/avoid.slice", 99, 0, u64::MAX, 0, Avoid),
        ]);
        let mut sorted = |compare, prefix| {
            oomd_sort_cgroup_contexts(&mut h, compare, prefix)
                .into_iter()
                .map(|c| c.path)
                .collect::<Vec<_>>()
        };

        assert_eq!(
            sorted(compare_swap_usage, None),
            [
                "/herp.slice/derp.scope",
                "/herp.slice/derp.scope/sheep.service",
                "/herp.slice",
                "/boop.slice",
                "/zupa.slice",
                "/avoid.slice",
            ]
        );
        assert_eq!(
            sorted(compare_pgscan_rate_and_memory_usage, None),
            [
                "/herp.slice",
                "/herp.slice/derp.scope/sheep.service",
                "/zupa.slice",
                "/herp.slice/derp.scope",
                "/boop.slice",
                "/avoid.slice",
            ]
        );
        assert_eq!(
            sorted(
                compare_pgscan_rate_and_memory_usage,
                Some("/herp.slice/derp.scope")
            ),
            [
                "/herp.slice/derp.scope/sheep.service",
                "/herp.slice/derp.scope"
            ]
        );
    }
}
