//! What `src/analyze/analyze.h` offers to the verbs: the options, and helpers that several of them need.

use sd_basic::calendarspec::calendar_spec_from_string;
use sd_basic::image_policy::ImagePolicy;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec, parse_time, parse_timestamp};
use sd_basic::{Errno, Result, log_notice};
use sd_bus::{Bus, BusResult, Decode};
use sd_bus_shared::bus_locator::{BusLocator, bus_get_property_value};
use sd_bus_shared::bus_util::{
    BusTransport, bus_connect_transport, bus_connect_transport_systemd, bus_log_connect_error,
};
use sd_shared::log_error_synthetic;
use sd_shared::pager::PagerFlags;
use sd_shared::pretty_print::CatFlags;
use sd_varlink::json::FormatFlags;

use crate::analyze_verify_util::RecursiveErrors;

pub const SYSTEMD1: &str = "org.freedesktop.systemd1";
pub const UNIT_INTERFACE: &str = "org.freedesktop.systemd1.Unit";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DotMode {
    All,
    Order,
    Require,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapabilityMode {
    Literal,
    Mask,
}

/// The variables `arg_*` of analyze.c, which every verb gets.
#[derive(Debug)]
pub struct Args {
    pub dot: DotMode,
    pub capability: CapabilityMode,
    pub dot_from_patterns: Vec<String>,
    pub dot_to_patterns: Vec<String>,
    pub fuzz: Usec,
    pub pager_flags: PagerFlags,
    pub cat_flags: CatFlags,
    pub transport: BusTransport,
    pub host: Option<String>,
    pub debugger: Option<String>,
    pub debugger_args: Vec<String>,
    pub runtime_scope: RuntimeScope,
    pub recursive_errors: Option<RecursiveErrors>,
    pub man: bool,
    pub generators: bool,
    pub instance: String,
    pub svg_timescale: f64,
    pub detailed_svg: bool,
    pub root: Option<String>,
    pub image: Option<String>,
    pub security_policy: Option<String>,
    pub offline: bool,
    pub threshold: u32,
    pub iterations: u32,
    pub base_time: Usec,
    pub unit: Option<String>,
    pub json_format_flags: FormatFlags,
    pub quiet: bool,
    pub profile: Option<String>,
    pub legend: bool,
    pub table: bool,
    pub image_policy: Option<ImagePolicy>,
    pub drm_device_path: Option<String>,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            dot: DotMode::All,
            capability: CapabilityMode::Literal,
            dot_from_patterns: Vec::new(),
            dot_to_patterns: Vec::new(),
            fuzz: 0,
            pager_flags: PagerFlags::empty(),
            cat_flags: CatFlags::empty(),
            transport: BusTransport::Local,
            host: None,
            debugger: None,
            debugger_args: Vec::new(),
            runtime_scope: RuntimeScope::System,
            recursive_errors: None,
            man: true,
            generators: false,
            instance: "test_instance".into(),
            svg_timescale: 1.0,
            detailed_svg: false,
            root: None,
            image: None,
            security_policy: None,
            offline: false,
            threshold: 100,
            iterations: 1,
            base_time: USEC_INFINITY,
            unit: None,
            json_format_flags: FormatFlags::OFF,
            quiet: false,
            profile: None,
            legend: true,
            table: false,
            image_policy: None,
            drm_device_path: None,
        }
    }
}

/// A connection that is closed when it goes, `sd_bus_flush_close_unref()`. That also ends the ssh behind a remote one.
pub struct ClosingBus(pub Bus);

impl std::ops::Deref for ClosingBus {
    type Target = Bus;

    fn deref(&self) -> &Bus {
        &self.0
    }
}

impl Drop for ClosingBus {
    fn drop(&mut self) {
        self.0.flush_close();
    }
}

/// `use_full_bus` asks for the bus rather than the manager alone, and is false afterwards if that is what it had to be.
pub fn acquire_bus_full(args: &Args, use_full_bus: &mut bool) -> Result<ClosingBus> {
    if *use_full_bus {
        match bus_connect_transport(args.transport, args.host.as_deref(), args.runtime_scope) {
            Ok(bus) => return Ok(ClosingBus(bus)),
            Err(Errno::EHOSTDOWN) => return Err(log_connect_error(args, Errno::EHOSTDOWN)),
            Err(_) => *use_full_bus = false,
        }
    }
    bus_connect_transport_systemd(args.transport, args.host.as_deref(), args.runtime_scope)
        .map(ClosingBus)
        .map_err(|e| log_connect_error(args, e))
}

fn log_connect_error(args: &Args, e: Errno) -> Errno {
    bus_log_connect_error(e, args.transport, args.runtime_scope)
}

/// A connection to the manager. The message about a failure, which all callers log in C, is part of it.
pub fn acquire_bus(args: &Args) -> Result<ClosingBus> {
    acquire_bus_full(args, &mut false)
}

/// A property of an object of the manager.
pub fn get_property<T>(bus: &Bus, path: &str, interface: &str, property: &str) -> BusResult<T>
where
    T: for<'a> Decode<'a>,
{
    let locator = BusLocator {
        destination: SYSTEMD1,
        path,
        interface,
    };
    bus_get_property_value(bus, &locator, property)
}

pub fn bus_get_unit_property_strv(bus: &Bus, path: &str, property: &str) -> Result<Vec<String>> {
    get_property(bus, path, UNIT_INTERFACE, property)
        .map_err(|e| log_error_synthetic!(e.errno(), "Failed to get unit property {property}: {e}"))
}

pub fn time_parsing_hint(p: &str, calendar: bool, timestamp: bool, timespan: bool) {
    if calendar && calendar_spec_from_string(p).is_ok() {
        log_notice!(
            "Hint: this expression is a valid calendar specification. Use 'systemd-analyze calendar \"{p}\"' instead?"
        );
    }
    if timestamp && parse_timestamp(p).is_ok() {
        log_notice!(
            "Hint: this expression is a valid timestamp. Use 'systemd-analyze timestamp \"{p}\"' instead?"
        );
    }
    if timespan && parse_time(p, USEC_PER_SEC).is_ok() {
        log_notice!(
            "Hint: this expression is a valid timespan. Use 'systemd-analyze timespan \"{p}\"' instead?"
        );
    }
}

/// `RET_GATHER()`: keeps the first error.
pub fn ret_gather<T>(ret: &mut Result, r: Result<T>) {
    if ret.is_ok() {
        *ret = r.map(drop);
    }
}
