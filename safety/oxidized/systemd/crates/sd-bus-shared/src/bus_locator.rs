//! `src/shared/bus-locator.c`: where the well-known services are, and shorthands to call them.

use sd_basic::Result;
use sd_bus::{Bus, BusResult, Decode, Encode, EncodeArgs, MatchRule, Message};

#[derive(Clone, Copy, Debug)]
pub struct BusLocator<'a> {
    pub destination: &'a str,
    pub path: &'a str,
    pub interface: &'a str,
}

macro_rules! locators {
    ($($name:ident = $dest:literal $path:literal $interface:literal;)*) => {$(
        pub const $name: BusLocator<'static> = BusLocator {
            destination: concat!("org.freedesktop.", $dest),
            path: concat!("/org/freedesktop/", $path),
            interface: concat!("org.freedesktop.", $interface),
        };
    )*};
}

locators! {
    BUS_HOME_MGR = "home1" "home1" "home1.Manager";
    BUS_HOSTNAME = "hostname1" "hostname1" "hostname1";
    BUS_IMPORT_MGR = "import1" "import1" "import1.Manager";
    BUS_LOCALE = "locale1" "locale1" "locale1";
    BUS_LOGIN_MGR = "login1" "login1" "login1.Manager";
    BUS_MACHINE_MGR = "machine1" "machine1" "machine1.Manager";
    BUS_NETWORK_MGR = "network1" "network1" "network1.Manager";
    BUS_OOM_MGR = "oom1" "oom1" "oom1.Manager";
    BUS_PORTABLE_MGR = "portable1" "portable1" "portable1.Manager";
    BUS_RESOLVE_MGR = "resolve1" "resolve1" "resolve1.Manager";
    BUS_SYSTEMD_MGR = "systemd1" "systemd1" "systemd1.Manager";
    BUS_SYSUPDATE_MGR = "sysupdate1" "sysupdate1" "sysupdate1.Manager";
    BUS_TIMEDATE = "timedate1" "timedate1" "timedate1";
    BUS_TIMESYNC_MGR = "timesync1" "timesync1" "timesync1.Manager";
}

/// Blocks for the reply.
pub fn bus_call_method<T: EncodeArgs>(
    bus: &Bus,
    locator: &BusLocator,
    member: &str,
    args: &T,
) -> BusResult<Message> {
    bus.call_method(
        Some(locator.destination),
        locator.path,
        Some(locator.interface),
        member,
        args,
    )
}

/// Returns the cookie of the reply.
pub fn bus_call_method_async<T: EncodeArgs>(
    bus: &Bus,
    locator: &BusLocator,
    member: &str,
    args: &T,
) -> Result<u64> {
    bus.call_method_async(
        Some(locator.destination),
        locator.path,
        Some(locator.interface),
        member,
        args,
    )
}

/// The property is the variant that comes next in the reply.
pub fn bus_get_property(bus: &Bus, locator: &BusLocator, member: &str) -> BusResult<Message> {
    bus.get_property(
        Some(locator.destination),
        locator.path,
        Some(locator.interface),
        member,
    )
}

/// `bus_get_property_trivial()`, `_string()` and `_strv()`: the type says which. Upstream has them for
/// a destination and so on as well, this is `sd_bus_get_property_*()` too.
pub fn bus_get_property_value<T>(bus: &Bus, locator: &BusLocator, member: &str) -> BusResult<T>
where
    T: for<'a> Decode<'a>,
{
    let reply = bus_get_property(bus, locator, member)?;
    let v = reply.read::<sd_bus::Variant<T>>()?;
    Ok(v.0)
}

pub fn bus_set_property<T: Encode>(
    bus: &Bus,
    locator: &BusLocator,
    member: &str,
    value: &T,
) -> BusResult {
    bus.set_property(
        Some(locator.destination),
        locator.path,
        Some(locator.interface),
        member,
        value,
    )
}

/// Has the bus send a signal, returns the rule to recognize it with. On a direct connection messages
/// have no sender, and it is not asked for.
pub fn bus_match_signal(bus: &Bus, locator: &BusLocator, member: &str) -> BusResult<MatchRule> {
    let rule = signal_rule(bus, locator, member)?;
    bus.add_match(&rule.to_string())?;
    Ok(rule)
}

pub fn bus_match_signal_async(bus: &Bus, locator: &BusLocator, member: &str) -> Result<MatchRule> {
    let rule = signal_rule(bus, locator, member)?;
    bus.add_match_async(&rule.to_string())?;
    Ok(rule)
}

fn signal_rule(bus: &Bus, locator: &BusLocator, member: &str) -> Result<MatchRule> {
    MatchRule::signal(
        bus.is_bus_client().then_some(locator.destination),
        Some(locator.path),
        Some(locator.interface),
        Some(member),
    )
}

pub fn bus_message_new_method_call(
    bus: &Bus,
    locator: &BusLocator,
    member: &str,
) -> Result<Message> {
    bus.new_method_call(
        Some(locator.destination),
        locator.path,
        Some(locator.interface),
        member,
    )
}
