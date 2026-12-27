//! `src/core/selinux-access.c`. The reference build has no SELinux support, hence everything is
//! allowed. The calls are where upstream has them, so that support only has to be added here.

use sd_bus::{BusResult, Message};

use crate::manager::Manager;
use crate::unit::UnitIdx;
use crate::varlink::VarlinkLink;

pub fn mac_selinux_access_check(_m: &Manager, _message: &Message, _permission: &str) -> BusResult {
    Ok(())
}

pub fn mac_selinux_unit_access_check(
    _m: &Manager,
    _u: UnitIdx,
    _message: &Message,
    _permission: &str,
) -> BusResult {
    Ok(())
}

pub fn mac_selinux_access_check_varlink(
    _m: &Manager,
    _link: &VarlinkLink,
    _permission: &str,
) -> sd_basic::Result {
    Ok(())
}

pub fn mac_selinux_unit_access_check_varlink(
    _m: &Manager,
    _u: UnitIdx,
    _link: &VarlinkLink,
    _permission: &str,
) -> sd_basic::Result {
    Ok(())
}
