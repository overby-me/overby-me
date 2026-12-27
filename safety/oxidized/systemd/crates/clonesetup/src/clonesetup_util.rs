//! `src/clonesetup/clonesetup-util.c`

use sd_basic::path_util::{
    filename_is_valid, path_is_absolute, path_is_normalized, path_startswith,
};
use sd_basic::string_util::{StringSafeFlags, string_is_safe};
use sd_basic::{Errno, Result};
use sd_shared::log_error_synthetic;

fn validate_dev_path(what: &str, path: &str) -> Result {
    if !string_is_safe(path, StringSafeFlags::empty())
        || !path_is_normalized(path)
        || !path_is_absolute(path)
        || path_startswith(path, "/dev/").is_none()
    {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invalid {what} device path '{path}'."
        ));
    }
    Ok(())
}

pub fn validate_fields(
    name: &str,
    src: &str,
    dst: &str,
    meta: &str,
    options: Option<&str>,
) -> Result {
    if !filename_is_valid(name) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invalid clone name '{name}'."
        ));
    }
    validate_dev_path("source", src)?;
    validate_dev_path("destination", dst)?;
    validate_dev_path("metadata", meta)?;
    if let Some(options) = options
        && !string_is_safe(options, StringSafeFlags::empty())
    {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invalid options '{options}'."
        ));
    }
    Ok(())
}
