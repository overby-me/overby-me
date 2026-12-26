//! Finding the programs that belong to us.
//!
//! Upstream also looks next to the running program if that comes from a build tree, which it knows
//! by the run path of the shared libraries. There is nothing like that here.

use crate::env_util::secure_getenv;
use crate::path_util::{
    find_executable_full, open_and_check_executable, path_extract_filename_full,
};
use crate::process_util::{exec_path, execvp_safe};
use crate::{Errno, Result};
use std::os::fd::OwnedFd;

/// The variable that says to use another program: `$SYSTEMD_FOOBAR_PATH` in place of systemd-foobar.
fn environment_variable_for(path: &str) -> Result<String> {
    let (name, is_directory) = path_extract_filename_full(path)?;
    if is_directory {
        return Err(Errno::EISDIR);
    }
    Ok(format!(
        "{}_PATH",
        name.to_ascii_uppercase().replace('-', "_")
    ))
}

/// Like execv(). Only returns if that fails.
pub fn invoke_callout_binary(path: &str, argv: &[String]) -> Errno {
    let variable = match environment_variable_for(path) {
        Ok(v) => v,
        Err(e) => return e,
    };
    match secure_getenv(&variable) {
        // An explicit setting counts, so do not fall back.
        Some(path) => {
            let env: Vec<String> = std::env::vars_os()
                .filter_map(|(k, v)| Some(format!("{}={}", k.to_str()?, v.to_str()?)))
                .collect();
            exec_path(&path, argv, &env)
        }
        None => execvp_safe(path, argv),
    }
}

/// Opens the program with `O_PATH` instead of executing it. Also returns where it is.
pub fn pin_callout_binary(path: &str) -> Result<(String, OwnedFd)> {
    match secure_getenv(&environment_variable_for(path)?) {
        Some(path) => open_and_check_executable(&path, None),
        None => find_executable_full(path, None, None, true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variables_are_named_after_the_program() {
        let name = environment_variable_for("/usr/lib/systemd/systemd-executor");
        assert_eq!(name.as_deref(), Ok("SYSTEMD_EXECUTOR_PATH"));
        assert_eq!(
            environment_variable_for("/usr/lib/systemd/"),
            Err(Errno::EISDIR)
        );
    }

    #[test]
    fn pinned_program_has_an_absolute_path() {
        let (path, _fd) = pin_callout_binary("sh").unwrap();
        assert!(path.starts_with('/'));
        assert_eq!(
            pin_callout_binary("/nonexistent/program").err(),
            Some(Errno::ENOENT)
        );
    }
}
