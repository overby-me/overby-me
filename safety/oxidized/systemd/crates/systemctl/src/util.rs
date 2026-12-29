//! `src/systemctl/systemctl-util.c`

use std::collections::HashMap;

use nix::unistd::Pid;
use sd_basic::ask_password_agent::ask_password_agent_open_if_enabled;
use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::dropin::unit_file_find_dropin_paths;
use sd_basic::env_util::getenv_bool;
use sd_basic::errno::strerror;
use sd_basic::exit_status::{
    EXIT_NOPERMISSION, EXIT_NOTCONFIGURED, EXIT_NOTIMPLEMENTED, EXIT_NOTINSTALLED,
};
use sd_basic::glob_util::string_is_glob;
use sd_basic::install::{UnitFileFlags, UnitFileState};
use sd_basic::log::{LOG_DEBUG, LOG_ERR};
use sd_basic::path_lookup::LookupPaths;
use sd_basic::path_util::{is_path, path_join, path_make_absolute_cwd};
use sd_basic::pidref::{PidRef, pidref_set_pid, pidref_verify};
use sd_basic::polkit_agent::polkit_agent_open_if_enabled;
use sd_basic::reboot_util::{RebootFlags, reboot_with_parameter};
use sd_basic::sd_daemon::sd_booted;
use sd_basic::stat_util::null_or_empty_path;
use sd_basic::strv::{strv_contains, strv_extend_strv, strv_fnmatch_or_empty, strv_uniq};
use sd_basic::unit_def::{UnitActiveState, unit_dbus_path_from_name, unit_name_from_dbus_path};
use sd_basic::unit_file::{unit_file_build_name_map, unit_file_find_fragment};
use sd_basic::unit_name::{
    UnitNameFlags, UnitNameMangle, unit_name_is_valid, unit_name_mangle,
    unit_name_mangle_with_suffix, unit_name_template,
};
use sd_basic::{
    Errno, Result, log_debug_errno_field, log_error, log_error_errno, log_error_errno_field,
    log_info, log_warning, log_warning_errno,
};
use sd_bus::names::*;
use sd_bus::{Bus, BusResult, Decode, Error, ObjectPath, RuntimeScope};
use sd_bus_shared::bus_locator::*;
use sd_bus_shared::bus_map_properties::{BusPropertiesMap, bus_map_all_properties};
use sd_bus_shared::bus_property;
use sd_bus_shared::bus_unit_util::{UnitInfo, bus_parse_unit_info, unit_load_state};
use sd_bus_shared::bus_util::*;
use sd_shared::format_table::Table;
use sd_shared::log_error_synthetic;
use sd_shared::verbs::running_in_chroot_or_offline;
use sd_varlink::json::FormatFlags;

use crate::systemctl::{Action, Context, Dependency};

// The exit codes of the LSB "status" verb.
pub const EXIT_PROGRAM_RUNNING_OR_SERVICE_OK: i32 = 0;
pub const EXIT_PROGRAM_DEAD_AND_PID_EXISTS: i32 = 1;
pub const EXIT_PROGRAM_NOT_RUNNING: i32 = 3;
pub const EXIT_PROGRAM_OR_SERVICES_STATUS_UNKNOWN: i32 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BusFocus {
    /// The bus of the system or the user.
    Full,
    /// The manager itself, directly if possible.
    Manager,
}

pub const SYSTEMD1: &str = "org.freedesktop.systemd1";
pub const UNIT_INTERFACE: &str = "org.freedesktop.systemd1.Unit";

/// `RET_GATHER()`: keeps the first error.
pub fn ret_gather<T>(ret: &mut Result, r: Result<T>) {
    if ret.is_ok() {
        *ret = r.map(drop);
    }
}

/// A property of a unit, by default of the interface that all types have.
pub fn get_unit_property<T>(bus: &Bus, unit: &str, interface: &str, member: &str) -> BusResult<T>
where
    T: for<'a> Decode<'a>,
{
    get_property(bus, &unit_dbus_path_from_name(unit), interface, member)
}

pub fn get_property<T>(bus: &Bus, path: &str, interface: &str, member: &str) -> BusResult<T>
where
    T: for<'a> Decode<'a>,
{
    bus_get_property_value(
        bus,
        &BusLocator {
            destination: SYSTEMD1,
            path,
            interface,
        },
        member,
    )
}

impl Context {
    pub fn acquire_bus(&mut self, focus: BusFocus) -> Result<Bus> {
        self.acquire_bus_full(focus, false)
    }

    /// `graceful` is for a caller that can do without a bus.
    pub fn acquire_bus_full(&mut self, mut focus: BusFocus, graceful: bool) -> Result<Bus> {
        if self.runtime_scope == RuntimeScope::Global {
            return Err(log_error_synthetic!(
                Errno::EOPNOTSUPP,
                "--global is not supported for this operation."
            ));
        }

        // The manager can only be reached directly if it is local.
        if !matches!(self.transport, BusTransport::Local | BusTransport::Capsule)
            || getenv_bool("SYSTEMCTL_FORCE_BUS") == Ok(true)
        {
            focus = BusFocus::Full;
        }

        if let Some(bus) = &self.buses[focus as usize] {
            return Ok(bus.clone());
        }
        let host = self.host.as_deref();
        let bus = match focus {
            BusFocus::Manager => {
                bus_connect_transport_systemd(self.transport, host, self.runtime_scope)
            }
            BusFocus::Full => {
                bus_connect_transport_or_exit(self.transport, host, self.runtime_scope)
            }
        }
        .map_err(|e| {
            let quiet = graceful && focus == BusFocus::Full && e == Errno::ECONNREFUSED;
            bus_log_connect_full(
                if quiet { LOG_DEBUG } else { LOG_ERR },
                e,
                self.transport,
                self.runtime_scope,
            )
        })?;
        bus.set_allow_interactive_authorization(self.ask_password);
        self.buses[focus as usize] = Some(bus.clone());
        Ok(bus)
    }

    pub fn release_busses(&mut self) {
        for bus in self.buses.iter_mut().filter_map(Option::take) {
            bus.flush_close();
        }
    }

    fn local(&self) -> bool {
        self.transport == BusTransport::Local
    }

    pub fn ask_password_agent_open_maybe(&self) {
        if !self.dry_run && self.is_system() {
            let _ = ask_password_agent_open_if_enabled(self.local(), self.ask_password);
        }
    }

    pub fn polkit_agent_open_maybe(&self) {
        if self.is_system() {
            let _ = polkit_agent_open_if_enabled(self.local(), self.ask_password);
        }
    }

    pub fn pager_open(&self) {
        sd_shared::pager::pager_open(self.pager_flags);
    }

    pub fn mangle_flags(&self) -> UnitNameMangle {
        if self.quiet {
            UnitNameMangle::empty()
        } else {
            UnitNameMangle::WARN
        }
    }

    /// How to address the same manager in hints.
    pub fn user_option(&self) -> &'static str {
        if self.is_system() { "" } else { " --user" }
    }
}

/// The exit status for errors that have one of their own.
pub fn translate_bus_error_to_exit_status(error: &Error) -> Result<i32> {
    if error.has_names(&[
        SD_BUS_ERROR_ACCESS_DENIED,
        BUS_ERROR_ONLY_BY_DEPENDENCY,
        BUS_ERROR_NO_ISOLATION,
        BUS_ERROR_TRANSACTION_IS_DESTRUCTIVE,
    ]) {
        return Ok(EXIT_NOPERMISSION);
    }
    if error.has_name(BUS_ERROR_NO_SUCH_UNIT) {
        return Ok(EXIT_NOTINSTALLED);
    }
    if error.has_names(&[
        BUS_ERROR_JOB_TYPE_NOT_APPLICABLE,
        SD_BUS_ERROR_NOT_SUPPORTED,
    ]) {
        return Ok(EXIT_NOTIMPLEMENTED);
    }
    if error.has_name(BUS_ERROR_LOAD_FAILED) {
        return Ok(EXIT_NOTCONFIGURED);
    }
    Err(error.errno())
}

pub fn get_state_one_unit(bus: &Bus, unit: &str) -> Result<UnitActiveState> {
    let buf: String = get_unit_property(bus, unit, UNIT_INTERFACE, "ActiveState")
        .map_err(|e| log_error_errno_field!(e.errno(), "Failed to retrieve unit state: {e}"))?;
    UnitActiveState::from_string(&buf).ok_or_else(|| {
        log_error_errno_field!(Errno::EINVAL, "Invalid unit state '{buf}' for: {unit}")
    })
}

pub fn get_sub_state_one_unit(bus: &Bus, unit: &str) -> Result<String> {
    get_unit_property(bus, unit, UNIT_INTERFACE, "SubState")
        .map_err(|e| log_error_errno_field!(e.errno(), "Failed to retrieve unit sub state: {e}"))
}

/// The units that match the patterns and the options. `machine` is where the bus leads to.
pub fn get_unit_list(
    c: &Context,
    bus: &Bus,
    machine: Option<&str>,
    patterns: &[String],
) -> Result<Vec<UnitInfo>> {
    let list = |member: &str, patterns: Option<&[String]>| -> Result<BusResult<sd_bus::Message>> {
        let mut m = bus_message_new_method_call(bus, &BUS_SYSTEMD_MGR, member)
            .map_err(bus_log_create_error)?;
        m.append(&c.states).map_err(bus_log_create_error)?;
        if let Some(patterns) = patterns {
            m.append(patterns).map_err(bus_log_create_error)?;
        }
        Ok(bus.call(m, 0))
    };

    let mut fallback = false;
    let reply = match list("ListUnitsByPatterns", Some(patterns))? {
        Err(e) if e.has_names(&[SD_BUS_ERROR_UNKNOWN_METHOD, SD_BUS_ERROR_ACCESS_DENIED]) => {
            log_debug_errno_field!(
                e,
                "Failed to list units: {e} Falling back to ListUnitsFiltered method."
            );
            fallback = true;
            list("ListUnitsFiltered", None)?
        }
        r => r,
    }
    .map_err(|e| log_error_errno_field!(e.errno(), "Failed to list units: {e}"))?;

    reply
        .enter_container(b'a', Some("(ssssssouso)"))
        .map_err(bus_log_parse_error)?;
    let mut unit_infos = Vec::new();
    while let Some(mut u) = bus_parse_unit_info(&reply).map_err(bus_log_parse_error)? {
        u.machine = machine.map(Into::into);
        if output_show_unit(c, &u, if fallback { patterns } else { &[] }) {
            unit_infos.push(u);
        }
    }
    Ok(unit_infos)
}

/// The names of the units, and whether there were patterns among them.
pub fn expand_unit_names(
    c: &Context,
    bus: &Bus,
    names: &[String],
    suffix: Option<&str>,
) -> Result<(Vec<String>, bool)> {
    let (mut mangled, mut globs) = (Vec::new(), Vec::new());
    for name in names {
        let options = UnitNameMangle::GLOB | c.mangle_flags();
        let t = unit_name_mangle_with_suffix(name, None, options, suffix.unwrap_or(".service"))
            .map_err(|e| log_error_errno!(e, "Failed to mangle name"))?;
        if string_is_glob(&t) {
            &mut globs
        } else {
            &mut mangled
        }
        .push(t);
    }

    // This is fairly expensive for the manager, so only ask if there is a pattern.
    let expanded = !globs.is_empty();
    if expanded {
        mangled.extend(
            get_unit_list(c, bus, None, &globs)?
                .into_iter()
                .map(|u| u.id),
        );
    }
    Ok((mangled, expanded))
}

fn get_active_triggering_units(bus: &Bus, unit: &str, ignore_masked: bool) -> Result<Vec<String>> {
    let name = unit_name_mangle(unit, UnitNameMangle::empty())?;
    if unit_name_is_valid(&name, UnitNameFlags::TEMPLATE)
        || (ignore_masked && unit_is_masked(bus, &name)?)
    {
        return Ok(vec![]);
    }

    let triggered_by: Vec<String> = get_unit_property(bus, &name, UNIT_INTERFACE, "TriggeredBy")
        .map_err(|e| {
            log_debug_errno_field!(
                e,
                "Failed to get TriggeredBy property of unit '{name}': {e}"
            );
            e.errno()
        })?;
    let mut active = vec![];
    for i in triggered_by {
        if get_state_one_unit(bus, &i)?.is_active_or_reloading() {
            active.push(i);
        }
    }
    Ok(active)
}

pub fn warn_triggering_units(bus: &Bus, unit: &str, operation: &str, ignore_masked: bool) {
    match get_active_triggering_units(bus, unit, ignore_masked) {
        // A linked unit is gone after it was disabled.
        Err(Errno::ENOENT) => {}
        Err(e) => {
            log_warning_errno!(e, "Failed to get triggering units for '{unit}', ignoring");
        }
        Ok(l) if l.is_empty() => {}
        Ok(l) => log_warning!(
            "{operation} '{unit}', but its triggering units are still active:\n{}",
            l.join(", ")
        ),
    }
}

/// Only for a warning, hence every error means no.
pub fn need_daemon_reload(bus: &Bus, unit: &str) -> bool {
    // GetUnit() does not load the unit.
    let get = || -> BusResult<bool> {
        let reply = bus_call_method(bus, &BUS_SYSTEMD_MGR, "GetUnit", &(unit,))?;
        get_property(
            bus,
            &reply.read::<ObjectPath>()?,
            UNIT_INTERFACE,
            "NeedDaemonReload",
        )
    };
    get().unwrap_or(false)
}

pub fn warn_unit_file_changed(c: &Context, unit: &str) {
    if !c.no_warn {
        log_warning!(
            "Warning: The unit file, source configuration file or drop-ins of {unit} changed on disk. \
             Run 'systemctl{} daemon-reload' to reload units.",
            c.user_option()
        );
    }
}

fn unit_file_find_path(c: &Context, lp: &LookupPaths, unit_name: &str) -> Result<Option<String>> {
    for p in &lp.search_path {
        let path = path_join(&[p, unit_name]);
        match chase(&path, c.root.as_deref(), ChaseFlags::empty()) {
            Ok(chased) => return Ok(Some(chased.path)),
            Err(Errno::ENOENT) => {}
            Err(e) => return Err(log_error_errno!(e, "Failed to access path \"{path}\"")),
        }
    }
    Ok(None)
}

/// The names of all units, only read if needed.
#[derive(Default)]
pub struct NameMaps {
    ids: Option<HashMap<String, String>>,
    names: Option<HashMap<String, Vec<String>>>,
}

/// Where a unit is on disk.
#[derive(Default)]
pub struct UnitPaths {
    pub fragment_path: Option<String>,
    pub dropin_paths: Vec<String>,
}

impl UnitPaths {
    pub fn is_empty(&self) -> bool {
        self.fragment_path.is_none() && self.dropin_paths.is_empty()
    }
}

/// Finds the unit file and its drop-ins, by asking the manager if there is a `bus`. ERFKILL if the
/// unit is masked and EKEYREJECTED if the manager could not load it are the only errors that are not
/// logged.
pub fn unit_find_paths(
    c: &Context,
    bus: Option<&Bus>,
    unit_name: &str,
    lp: &LookupPaths,
    maps: &mut NameMaps,
) -> Result<UnitPaths> {
    let mut paths = UnitPaths::default();
    match bus {
        Some(bus)
            if install_client_side(c) == InstallClientSide::No
                && !unit_name_is_valid(unit_name, UnitNameFlags::TEMPLATE) =>
        {
            unit_find_paths_bus(bus, unit_name, &mut paths)?;
        }
        _ => {
            if maps.names.is_none() {
                unit_file_build_name_map(lp, None, &mut maps.ids, &mut maps.names, None)?;
            }
            let (ids, names) = (
                maps.ids.get_or_insert_default(),
                maps.names.get_or_insert_default(),
            );
            let (path, aliases) = unit_file_find_fragment(ids, names, unit_name, true)
                .map_err(|e| log_error_errno!(e, "Failed to find fragment for '{unit_name}'"))?;
            if let Some(path) = path {
                if null_or_empty_path(path).map_err(|e| {
                    log_error_errno!(e, "Failed to check if '{unit_name}' is masked")
                })? {
                    return Err(Errno::ERFKILL);
                }
                paths.fragment_path = Some(path.into());
            }
            paths.dropin_paths = unit_file_find_dropin_paths(
                c.root.as_deref(),
                &lp.search_path,
                None,
                ".d",
                Some(".conf"),
                None,
                aliases.iter().map(String::as_str),
            )?;
        }
    }

    if paths.is_empty() && c.force == 0 {
        log_error!("No files found for {unit_name}.");
    }
    Ok(paths)
}

fn unit_find_paths_bus(bus: &Bus, unit_name: &str, paths: &mut UnitPaths) -> Result {
    fn get<T: for<'a> Decode<'a>>(bus: &Bus, unit_name: &str, member: &str) -> Result<T> {
        get_unit_property(bus, unit_name, UNIT_INTERFACE, member)
            .map_err(|e| log_error_errno_field!(e.errno(), "Failed to get {member}: {e}"))
    }

    match get::<String>(bus, unit_name, "LoadState")?.as_str() {
        "masked" => return Err(Errno::ERFKILL),
        "not-found" => return Ok(()),
        "loaded" | "bad-setting" => {}
        _ => return Err(Errno::EKEYREJECTED),
    }
    paths.fragment_path =
        Some(get::<String>(bus, unit_name, "FragmentPath")?).filter(|p| !p.is_empty());
    paths.dropin_paths = get(bus, unit_name, "DropInPaths")?;
    Ok(())
}

/// Whether there is a unit file for the name or the template it is an instance of.
fn unit_find_template_path(c: &Context, unit_name: &str, lp: &LookupPaths) -> Result<bool> {
    if unit_file_find_path(c, lp, unit_name)?.is_some() {
        return Ok(true);
    }
    match unit_name_template(unit_name) {
        Ok(t) => Ok(unit_file_find_path(c, lp, &t)?.is_some()),
        Err(Errno::EINVAL) => Ok(false),
        Err(e) => Err(log_error_errno!(e, "Failed to determine template name")),
    }
}

pub fn unit_is_masked(bus: &Bus, unit: &str) -> Result<bool> {
    if unit_name_is_valid(unit, UnitNameFlags::TEMPLATE) {
        let reply =
            bus_call_method(bus, &BUS_SYSTEMD_MGR, "GetUnitFileState", &(unit,)).map_err(|e| {
                log_debug_errno_field!(e, "Failed to get UnitFileState for '{unit}': {e}");
                e.errno()
            })?;
        let state = reply.read::<&str>().map_err(bus_log_parse_error_debug)?;
        return Ok(matches!(state, "masked" | "masked-runtime"));
    }
    Ok(unit_load_state(bus, unit)? == "masked")
}

pub fn unit_exists(c: &mut Context, lp: &LookupPaths, unit: &str) -> Result<bool> {
    #[derive(Default)]
    struct UnitStateInfo {
        load_state: Option<String>,
        active_state: Option<String>,
    }
    static PROPERTY_MAP: &[BusPropertiesMap<UnitStateInfo>] = &[
        bus_property!("LoadState", "s", load_state),
        bus_property!("ActiveState", "s", active_state),
    ];

    if unit_name_is_valid(unit, UnitNameFlags::TEMPLATE) {
        return unit_find_template_path(c, unit, lp);
    }

    let bus = c.acquire_bus(BusFocus::Manager)?;
    let mut info = UnitStateInfo::default();
    bus_map_all_properties(
        &bus,
        SYSTEMD1,
        &unit_dbus_path_from_name(unit),
        PROPERTY_MAP,
        &mut info,
    )
    .map_err(|e| log_error_errno_field!(e.errno(), "Failed to get properties: {e}"))?;
    Ok(info.load_state.as_deref() != Some("not-found")
        || info.active_state.as_deref() != Some("inactive"))
}

/// Each name, followed by its dependencies.
pub fn append_unit_dependencies(c: &Context, bus: &Bus, names: &[String]) -> Vec<String> {
    let mut with_deps = Vec::new();
    for name in names {
        with_deps.push(name.clone());
        if let Ok(deps) = unit_get_dependencies(c, bus, name) {
            strv_extend_strv(&mut with_deps, &deps, true);
        }
    }
    with_deps
}

pub fn maybe_extend_with_unit_dependencies(c: &Context, bus: &Bus, list: &mut Vec<String>) {
    if c.with_dependencies {
        *list = append_unit_dependencies(c, bus, list);
    }
}

pub fn unit_get_dependencies(c: &Context, bus: &Bus, name: &str) -> Result<Vec<String>> {
    #[derive(Default)]
    struct Deps {
        deps: Vec<String>,
    }

    macro_rules! map {
        ($($member:literal)*) => { &[$(bus_property!($member, "as", deps)),*] };
    }
    static MAPS: [&[BusPropertiesMap<Deps>]; 4] = [
        map!["Requires" "Requisite" "Wants" "ConsistsOf" "BindsTo" "Upholds"],
        map!["RequiredBy" "RequisiteOf" "WantedBy" "PartOf" "BoundBy" "UpheldBy"],
        map!["After"],
        map!["Before"],
    ];
    let map = MAPS[match c.dependency {
        Dependency::Forward => 0,
        Dependency::Reverse => 1,
        Dependency::After => 2,
        Dependency::Before => 3,
    }];

    let mut deps = Deps::default();
    bus_map_all_properties(
        bus,
        SYSTEMD1,
        &unit_dbus_path_from_name(name),
        map,
        &mut deps,
    )
    .map_err(|e| log_error_errno_field!(e.errno(), "Failed to get properties of {name}: {e}"))?;
    // There can be several kinds of dependencies on the same unit.
    strv_uniq(&mut deps.deps);
    Ok(deps.deps)
}

pub fn unit_type_suffix(unit: &str) -> &str {
    unit.rsplit_once('.').map_or("", |(_, suffix)| suffix)
}

pub fn output_show_unit(c: &Context, u: &UnitInfo, patterns: &[String]) -> bool {
    if !strv_fnmatch_or_empty(patterns, &u.id, libc::FNM_NOESCAPE) {
        return false;
    }
    if !c.types.is_empty() && !strv_contains(&c.types, unit_type_suffix(&u.id)) {
        return false;
    }
    if c.all {
        return true;
    }
    // --all is not only about states, it also shows the units that follow others, i.e. devices that
    // appear under several names.
    if !u.following.is_empty() {
        return false;
    }
    !c.states.is_empty() || u.job_id > 0 || u.active_state != "inactive"
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallClientSide {
    No,
    Override,
    ArgRoot,
    Offline,
    NotBooted,
    GlobalScope,
}

/// Whether enable, disable and so on are done by ourselves instead of by the manager, and why.
pub fn install_client_side(c: &Context) -> InstallClientSide {
    // Not supported, for debugging.
    if getenv_bool("SYSTEMCTL_INSTALL_CLIENT_SIDE") == Ok(true) {
        return InstallClientSide::Override;
    }
    if c.root.as_ref().is_some_and(|r| !r.is_empty()) {
        return InstallClientSide::ArgRoot;
    }
    if running_in_chroot_or_offline() {
        return InstallClientSide::Offline;
    }
    if !sd_booted().unwrap_or(false) {
        return InstallClientSide::NotBooted;
    }
    if c.runtime_scope == RuntimeScope::Global {
        return InstallClientSide::GlobalScope;
    }
    InstallClientSide::No
}

pub fn output_table(c: &Context, table: &mut Table) -> Result {
    if c.output.is_json() {
        table
            .print_json(c.output.to_json_format_flags() | FormatFlags::COLOR_AUTO)
            .map_err(|e| log_error_errno!(e, "Failed to print table"))
    } else {
        let s = table
            .format_to_string()
            .map_err(|e| log_error_errno!(e, "Failed to print table"))?;
        print!("{s}");
        Ok(())
    }
}

/// The preset is not shown for states where it would only confuse.
pub fn show_preset_for_state(state: Option<UnitFileState>) -> bool {
    !matches!(
        state,
        Some(
            UnitFileState::Alias
                | UnitFileState::Static
                | UnitFileState::Generated
                | UnitFileState::Transient
        )
    )
}

pub fn unit_file_flags_from_args(c: &Context) -> UnitFileFlags {
    let mut flags = UnitFileFlags::empty();
    flags.set(UnitFileFlags::RUNTIME, c.runtime);
    flags.set(UnitFileFlags::FORCE, c.force > 0);
    flags
}

/// Unit names are completed, and paths made absolute.
pub fn mangle_names(
    c: &Context,
    operation: &str,
    original_names: &[String],
) -> Result<Vec<String>> {
    original_names
        .iter()
        .map(|name| {
            if is_path(name) {
                path_make_absolute_cwd(name)
            } else {
                unit_name_mangle_with_suffix(name, Some(operation), c.mangle_flags(), ".service")
            }
            .map_err(|e| log_error_errno!(e, "Failed to mangle unit name or path '{name}'"))
        })
        .collect()
}

/// Only returns if it did not work, or with --dry-run.
pub fn halt_now(c: &Context, a: Action) -> Result {
    fn reboot(cmd: libc::c_int) -> Result {
        // SAFETY: takes a constant only.
        Errno::result(unsafe { libc::reboot(cmd) }).map(drop)
    }

    // The kernel flushes the disks itself, but not the file systems.
    if !c.no_sync && !c.dry_run {
        nix::unistd::sync();
    }
    // From here on Ctrl-Alt-Del is handled by the kernel.
    if !c.dry_run {
        let _ = reboot(libc::RB_ENABLE_CAD);
    }

    let (message, cmd) = match a {
        Action::Halt => ("Halting.", libc::RB_HALT_SYSTEM),
        Action::Poweroff => ("Powering off.", libc::RB_POWER_OFF),
        _ => {
            let mut flags = RebootFlags::FALLBACK;
            flags.set(RebootFlags::LOG, !c.quiet);
            flags.set(RebootFlags::DRY_RUN, c.dry_run);
            return reboot_with_parameter(flags);
        }
    };
    if !c.quiet {
        log_info!("{message}");
    }
    if c.dry_run { Ok(()) } else { reboot(cmd) }
}

/// The unit a process belongs to.
pub struct UnitOfProcess {
    pub unit: String,
    pub path: String,
}

/// PID 0 stands for our own process.
pub fn get_unit_by_pid(bus: &Bus, pid: libc::pid_t) -> Result<UnitOfProcess> {
    let reply =
        bus_call_method(bus, &BUS_SYSTEMD_MGR, "GetUnitByPID", &(pid as u32,)).map_err(|e| {
            if e.has_name(BUS_ERROR_NO_UNIT_FOR_PID) {
                log_error_errno_field!(e, "{e}");
            } else {
                let pid = if pid > 0 {
                    Pid::from_raw(pid)
                } else {
                    nix::unistd::getpid()
                };
                log_error_errno_field!(e, "Failed to get unit that PID {pid} belongs to: {e}");
            }
            e.errno()
        })?;
    let path: String = reply
        .read::<ObjectPath>()
        .map_err(bus_log_parse_error)?
        .into();
    let unit = unit_name_from_dbus_path(&path).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to extract unit name from D-Bus object path '{path}'"
        )
    })?;
    Ok(UnitOfProcess { unit, path })
}

/// EOPNOTSUPP, which is not logged, if there is no pidfd or the manager does not know the method.
fn get_unit_by_pidfd(bus: &Bus, pid: &PidRef) -> Result<UnitOfProcess> {
    let fd = pid.pidfd().ok_or(Errno::EOPNOTSUPP)?;
    let reply = bus_call_method(bus, &BUS_SYSTEMD_MGR, "GetUnitByPIDFD", &(fd,)).map_err(|e| {
        if e.has_name(SD_BUS_ERROR_UNKNOWN_METHOD) {
            return Errno::EOPNOTSUPP;
        }
        if e.has_names(&[BUS_ERROR_NO_UNIT_FOR_PID, BUS_ERROR_NO_SUCH_PROCESS]) {
            log_error_errno_field!(e, "{e}");
        } else {
            log_error_errno_field!(e, "Failed to get unit that PID {} belongs to: {e}", pid.pid);
        }
        e.errno()
    })?;
    let (path, unit) = reply
        .read_args::<(ObjectPath, String)>()
        .map_err(bus_log_parse_error)?;
    Ok(UnitOfProcess {
        unit,
        path: path.into(),
    })
}

pub fn lookup_unit_by_pidref(
    c: &mut Context,
    bus: &Bus,
    pid: libc::pid_t,
) -> Result<UnitOfProcess> {
    if c.transport != BusTransport::Local {
        return get_unit_by_pid(bus, pid);
    }

    let pidref = pidref_set_pid(pid).map_err(|e| {
        if e == Errno::ESRCH {
            log_error!("PID {pid} doesn't exist or is already gone.");
        } else {
            log_error!("Failed to create reference to PID {pid}: {}", strerror(e));
        }
        e
    })?;

    if c.use_pidfd {
        match get_unit_by_pidfd(bus, &pidref) {
            Err(Errno::EOPNOTSUPP) => {
                c.use_pidfd = false;
                log_debug_errno_field!(
                    Errno::EOPNOTSUPP,
                    "Unable to look up process using pidfd, falling back to pid."
                );
            }
            r => return r,
        }
    }

    let unit = get_unit_by_pid(bus, pidref.pid)?;
    pidref_verify(&pidref)
        .map_err(|e| log_error_errno!(e, "Failed to verify our reference to PID {}", pidref.pid))?;
    Ok(unit)
}
