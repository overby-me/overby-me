//! `src/shared/vlan-util.c`

use sd_basic::conf_parser::ParseContext;
use sd_basic::log::LOG_WARNING;
use sd_basic::parse_util::{parse_range, safe_atou16};
use sd_basic::{Errno, Result, conf_log_errno_field};

pub const VLANID_MAX: u16 = 4094;
/// For what is not set.
pub const VLANID_INVALID: u16 = u16::MAX;

/// 0 is fine for the kernel.
pub fn vlanid_is_valid(id: u16) -> bool {
    id <= VLANID_MAX
}

/// ERANGE if it is a number, but none of a VLAN.
pub fn parse_vlanid(p: &str) -> Result<u16> {
    let id = safe_atou16(p)?;
    if vlanid_is_valid(id) {
        Ok(id)
    } else {
        Err(Errno::ERANGE)
    }
}

/// The first and the last, which may be the same.
pub fn parse_vid_range(p: &str) -> Result<(u16, u16)> {
    let (lower, upper) = parse_range(p)?;
    match (u16::try_from(lower), u16::try_from(upper)) {
        (Ok(lower), Ok(upper)) if lower <= upper && vlanid_is_valid(upper) => Ok((lower, upper)),
        _ => Err(Errno::EINVAL),
    }
}

/// `none` is 0.
pub fn config_parse_default_port_vlanid(c: &ParseContext<'_>, data: &mut u16) -> Result<bool> {
    if c.rvalue == "none" {
        *data = 0;
        return Ok(false);
    }
    config_parse_vlanid(c, data)
}

/// 0 to 4094.
pub fn config_parse_vlanid(c: &ParseContext<'_>, data: &mut u16) -> Result<bool> {
    match parse_vlanid(c.rvalue) {
        Ok(id) => *data = id,
        Err(Errno::ERANGE) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                Errno::ERANGE,
                "VLAN identifier outside of valid range 0…4094, ignoring: {}",
                c.rvalue
            );
        }
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse VLAN identifier value, ignoring: {}",
                c.rvalue
            );
        }
    }
    Ok(false)
}
