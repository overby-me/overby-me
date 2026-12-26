//! `src/shared/firstboot-util.c`

use crate::Errno;
use crate::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_get_key_optional};

crate::string_table! {
    pub enum FirstBootMode {
        No = "no",
        Interactive = "interactive",
        Headless = "headless",
    }
}

/// What `systemd.firstboot=` says. The error comes with the value if that is what is wrong.
pub fn firstboot_mode_from_cmdline() -> std::result::Result<FirstBootMode, (Errno, Option<String>)>
{
    let value =
        proc_cmdline_get_key_optional("systemd.firstboot", ProcCmdlineFlags::VALUE_OPTIONAL)
            .map_err(|e| (e, None))?;
    parse_mode(value.flatten())
}

fn parse_mode(
    value: Option<String>,
) -> std::result::Result<FirstBootMode, (Errno, Option<String>)> {
    match value {
        None => Ok(FirstBootMode::Interactive),
        Some(value) => FirstBootMode::from_string_with_boolean(&value, FirstBootMode::Interactive)
            .ok_or((Errno::EINVAL, Some(value))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn booleans_are_modes_too() {
        let parse = |s: &str| parse_mode(Some(s.into()));
        assert_eq!(parse_mode(None), Ok(FirstBootMode::Interactive));
        assert_eq!(parse("yes"), Ok(FirstBootMode::Interactive));
        assert_eq!(parse("0"), Ok(FirstBootMode::No));
        assert_eq!(parse("headless"), Ok(FirstBootMode::Headless));
        assert_eq!(parse("foo"), Err((Errno::EINVAL, Some("foo".into()))));
    }
}
