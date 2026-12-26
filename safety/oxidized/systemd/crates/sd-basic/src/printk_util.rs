use crate::extract_word::{ExtractFlags, extract_first_word};
use crate::log::LOG_DEBUG;
use crate::parse_util::safe_atoi;
use crate::sysctl_util::{sysctl_read, sysctl_write};
use crate::{Errno, Result};

/// The level up to which the kernel prints messages on the console.
pub fn sysctl_printk_read() -> Result<i32> {
    let values = sysctl_read("kernel/printk")
        .map_err(|e| log_debug_errno!(e, "Cannot read sysctl kernel.printk"))?;
    // The other values are the default for messages, the minimum, and the default at boot.
    let current = extract_first_word(&mut Some(values.as_str()), None, ExtractFlags::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to split out kernel printk priority"))?;
    let Some(current) = current else {
        log_debug!("Short read while reading kernel.printk sysctl");
        return Err(Errno::EINVAL);
    };
    safe_atoi(&current).map_err(|e| {
        log_full_errno_field!(
            LOG_DEBUG,
            e,
            "Failed to parse kernel.printk sysctl: {values}"
        )
    })
}

pub fn sysctl_printk_write(l: i32) -> Result {
    sysctl_write("kernel/printk", &l.to_string())
        .map_err(|e| log_debug_errno!(e, "Failed to set kernel.printk to {l}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_level_is_the_first_value() {
        let file = std::fs::read_to_string("/proc/sys/kernel/printk").unwrap();
        assert_eq!(
            sysctl_printk_read().unwrap().to_string(),
            file.split_whitespace().next().unwrap()
        );
    }
}
