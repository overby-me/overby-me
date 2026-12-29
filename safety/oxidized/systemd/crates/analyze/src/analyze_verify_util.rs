//! `src/analyze/analyze-verify-util.c`

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::rc::Rc;

use sd_basic::conf_parser::set_log_syntax_callback;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_WARNING, log_enabled};
use sd_basic::path_lookup::path_is_valid_search_path;
use sd_basic::path_util::{
    find_executable, find_executable_full, path_extract_directory, path_extract_filename,
    path_join, path_make_absolute_cwd,
};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::strv::strv_uniq;
use sd_basic::unit_def::{JobMode, UnitLoadState, UnitType};
use sd_basic::unit_name::{
    UnitNameFlags, unit_name_is_valid, unit_name_replace_instance, unit_name_template,
};
use sd_basic::{Errno, Result, log_debug, log_error_errno};
use sd_shared::pager::show_man_page;
use systemd_core::execute::{ExecCommand, ExecCommandFlags};
use systemd_core::job::JobType;
use systemd_core::manager::{
    Manager, ManagerTestRunFlags, manager_add_job, manager_clear_jobs, manager_free,
    manager_load_startable_unit_or_warn, manager_new, manager_startup,
};
use systemd_core::socket::socket_load_service_unit;
use systemd_core::unit::{UnitIdx, setenv_unit_path};
use systemd_core::unit_serialize::unit_dump;
use systemd_core::{
    log_unit_debug, log_unit_error, log_unit_error_errno, log_unit_error_errno_field,
};

use crate::analyze::{Args, ret_gather};

sd_basic::string_table! {
    /// Whose problems make the verification fail.
    pub enum RecursiveErrors {
        /// Those of all units that get loaded.
        Yes = "yes",
        /// Only those of the units asked for.
        No = "no",
        /// Those of the units asked for and of their direct dependencies.
        One = "one",
    }
}

pub fn verify_prepare_filename(filename: &str, instance: &str) -> Result<String> {
    let abspath = path_make_absolute_cwd(filename)?;
    let mut name = path_extract_filename(&abspath)?;
    if !unit_name_is_valid(&name, UnitNameFlags::ANY) {
        return Err(Errno::EINVAL);
    }
    if unit_name_is_valid(&name, UnitNameFlags::TEMPLATE) {
        name = unit_name_replace_instance(&name, instance)?;
    }
    let dir = path_extract_directory(&abspath)?;
    Ok(path_join(&[&dir, &name]))
}

fn find_unit_directory(p: &str) -> Result<String> {
    let a = path_make_absolute_cwd(p)?;
    if Path::new(&a).exists() {
        return path_extract_directory(&a);
    }

    let u = path_extract_filename(&a)?;
    if !unit_name_is_valid(&u, UnitNameFlags::INSTANCE) {
        return Err(Errno::ENOENT);
    }
    // It may be there as a template.
    let t = unit_name_template(&u)?;
    let d = path_extract_directory(&a)?;
    if Path::new(&path_join(&[&d, &t])).exists() {
        Ok(d)
    } else {
        Err(Errno::ENOENT)
    }
}

/// Puts the directories of the files in front of the search path for units, in our environment.
pub fn verify_set_unit_path(filenames: &[String]) -> Result {
    let mut ans: Vec<String> = filenames
        .iter()
        .filter_map(|f| find_unit_directory(f).ok())
        .collect();
    if ans.is_empty() {
        return Ok(());
    }
    strv_uniq(&mut ans);
    let mut joined = ans.join(":");

    // A colon at the end stands for the usual directories. An empty variable means that there are to be none.
    let old = sd_basic::env_util::getenv("SYSTEMD_UNIT_PATH");
    if !path_is_valid_search_path(old.as_deref().unwrap_or_default()) {
        return Err(Errno::EINVAL);
    }
    match old.as_deref() {
        Some("") => {}
        None | Some(":") => joined.push(':'),
        Some(old) => {
            joined.push(':');
            joined.push_str(old);
        }
    }
    setenv_unit_path(&joined)
}

fn verify_socket(m: &mut Manager, u: UnitIdx) -> Result {
    if m[u].unit_type() != UnitType::Socket {
        return Ok(());
    }
    let service = socket_load_service_unit(m, u, None).map_err(|e| {
        log_unit_error_errno!(m, u, e, "service unit for the socket cannot be loaded")
    })?;
    if m[service].load_state != UnitLoadState::Loaded {
        log_unit_error!(
            m,
            u,
            "service {} not loaded, socket cannot be started.",
            m[service].id
        );
        return Err(Errno::ENOENT);
    }
    log_unit_debug!(m, u, "using service unit {}.", m[service].id);
    Ok(())
}

/// The unit is for the message.
pub fn verify_executable(
    unit: Option<(&Manager, UnitIdx)>,
    exec: &ExecCommand,
    root: Option<&str>,
) -> Result {
    if exec.flags.contains(ExecCommandFlags::IGNORE_FAILURE) {
        return Ok(());
    }
    let path = &exec.path;
    find_executable_full(path, root, None, false)
        .map(drop)
        .map_err(|e| match unit {
            Some((m, u)) => log_unit_error_errno!(m, u, e, "Command {path} is not executable"),
            None => log_error_errno!(e, "Command {path} is not executable"),
        })
}

fn verify_executables(m: &Manager, u: UnitIdx, root: Option<&str>) -> Result {
    let commands: Vec<&ExecCommand> = match m[u].unit_type() {
        UnitType::Service => m[u].service().exec_command.iter().flatten().collect(),
        UnitType::Socket => m[u].socket().exec_command.iter().flatten().collect(),
        _ => Vec::new(),
    };
    let mut r = Ok(());
    for command in commands {
        ret_gather(&mut r, verify_executable(Some((m, u)), command, root));
    }
    r
}

fn verify_documentation(m: &Manager, u: UnitIdx, check_man: bool) -> Result {
    let mut r = Ok(());
    for p in &m[u].documentation {
        log_unit_debug!(m, u, "Found documentation item: {p}");
        let Some(page) = p.strip_prefix("man:").filter(|_| check_man) else {
            continue;
        };
        let k = show_man_page(page, true).map_err(|e| {
            let hint = if find_executable("man") == Err(Errno::ENOENT) {
                ", man may not be installed, pass --man=no to skip"
            } else {
                ""
            };
            log_unit_error_errno!(m, u, e, "Can't show {page}{hint}")
        });
        ret_gather(&mut r, k);
    }
    r
}

fn verify_unit(m: &mut Manager, u: UnitIdx, check_man: bool, root: Option<&str>) -> Result {
    if log_enabled(LOG_DEBUG) {
        let mut dump = String::new();
        unit_dump(m, u, &mut dump, "\t");
        print!("{dump}");
    }

    log_unit_debug!(m, u, "Creating {}/start job", m[u].id);
    let mut r = manager_add_job(m, JobType::Start, u, JobMode::Replace)
        .map(drop)
        .map_err(|e| {
            log_unit_error_errno_field!(m, u, e, "Failed to create {}/start: {e}", m[u].id);
            e.errno()
        });
    ret_gather(&mut r, verify_socket(m, u));
    ret_gather(&mut r, verify_executables(m, u, root));
    ret_gather(&mut r, verify_documentation(m, u, check_man));
    r
}

/// Runs the function with a manager for tests, and frees it afterwards.
pub fn with_test_manager<T>(
    scope: RuntimeScope,
    flags: ManagerTestRunFlags,
    root: Option<&str>,
    f: impl FnOnce(&mut Manager) -> Result<T>,
) -> Result<T> {
    let mut m = manager_new(scope, flags)
        .map_err(|e| log_error_errno!(e, "Failed to initialize manager"))?;
    log_debug!("Starting manager...");
    let r = manager_startup(&mut m, None, None, BTreeMap::new(), root).and_then(|()| f(&mut m));
    manager_free(m);
    r
}

/// The units with problems worse than a notice, whether that is logged or not.
#[derive(Clone, Default)]
struct SyntaxProblems(Rc<RefCell<BTreeSet<String>>>);

impl SyntaxProblems {
    fn collect(&self) {
        let units = self.0.clone();
        set_log_syntax_callback(Some(Box::new(move |message| {
            if message.level <= LOG_WARNING
                && let Some(unit) = message.at.unit
            {
                units.borrow_mut().insert(unit.into());
            }
        })));
    }
}

impl Drop for SyntaxProblems {
    fn drop(&mut self) {
        set_log_syntax_callback(None);
    }
}

pub fn verify_units(filenames: &[String], args: &Args) -> Result {
    let recursive_errors = args.recursive_errors;
    let mut flags = ManagerTestRunFlags::MINIMAL
        | ManagerTestRunFlags::ENV_GENERATORS
        | ManagerTestRunFlags::DONT_OPEN_EXECUTOR;
    flags.set(
        ManagerTestRunFlags::IGNORE_DEPENDENCIES,
        recursive_errors == Some(RecursiveErrors::No),
    );
    flags.set(ManagerTestRunFlags::GENERATORS, args.generators);

    if filenames.is_empty() {
        return Ok(());
    }

    let problems = SyntaxProblems::default();
    problems.collect();
    verify_set_unit_path(filenames)
        .map_err(|e| log_error_errno!(e, "Failed to set unit load path"))?;

    let root = args.root.as_deref();
    with_test_manager(args.runtime_scope, flags, root, |m| {
        verify_files(m, filenames, args)
    })?;

    let units = problems.0.borrow();
    match recursive_errors {
        _ if units.is_empty() => Ok(()),
        // What was loaded are all units that count.
        Some(RecursiveErrors::Yes | RecursiveErrors::No) => Err(Errno::ENOTRECOVERABLE),
        Some(RecursiveErrors::One) => {
            for filename in filenames {
                let unit_file = path_extract_filename(filename).map_err(|e| {
                    log_error_errno!(e, "Failed to extract file name from '{filename}'")
                })?;
                if units.contains(&unit_file) {
                    return Err(Errno::ENOTRECOVERABLE);
                }
            }
            Ok(())
        }
        None => Ok(()),
    }
}

fn verify_files(m: &mut Manager, filenames: &[String], args: &Args) -> Result {
    manager_clear_jobs(m);

    log_debug!("Loading remaining units from the command line...");
    let mut r = Ok(());
    let mut units = Vec::new();
    for filename in filenames {
        log_debug!("Handling {filename}...");
        let unit = verify_prepare_filename(filename, &args.instance)
            .map_err(|e| log_error_errno!(e, "Failed to prepare filename {filename}"))
            .and_then(|prepared| {
                manager_load_startable_unit_or_warn(m, None, Some(&prepared), LOG_ERR)
            });
        match unit {
            Ok(u) => units.push(u),
            Err(e) => ret_gather(&mut r, Err::<(), _>(e)),
        }
    }
    for u in units {
        ret_gather(&mut r, verify_unit(m, u, args.man, args.root.as_deref()));
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(path: &str, flags: ExecCommandFlags) -> ExecCommand {
        ExecCommand {
            path: path.into(),
            flags,
            ..Default::default()
        }
    }

    /// verify_nonexistent of test-verify.c. The shell is where POSIX has it, /bin/echo is not on all systems.
    #[test]
    fn executables() {
        let verify = |path, flags| verify_executable(None, &command(path, flags), None);
        let (none, ignore) = (ExecCommandFlags::empty(), ExecCommandFlags::IGNORE_FAILURE);
        assert_eq!(verify("/non/existent", ignore), Ok(()));
        assert!(verify("/non/existent", none).is_err());
        assert_eq!(verify("/bin/sh", none), Ok(()));
        assert_eq!(verify("/bin/sh", ignore), Ok(()));
    }

    /// verify_set_unit_path of test-verify.c. The only test that changes the variable.
    #[test]
    fn set_unit_path() {
        let tmp = sd_basic::tmpfile_util::mkdtemp_malloc(Some("/tmp/test-verify.XXXXXX")).unwrap();
        let unit = format!("{tmp}/test.service");
        std::fs::write(&unit, "[Unit]\nDescription=test\n").unwrap();
        let set = |value: Option<&str>| {
            sd_basic::env_util::set_unset_env("SYSTEMD_UNIT_PATH", value, true).unwrap();
        };
        let saved = std::env::var("SYSTEMD_UNIT_PATH").ok();

        for (old, expected) in [
            (None, Some(":")),
            (Some(""), Some("")),
            (Some(":"), Some(":")),
            (Some("/foo:"), Some(":/foo:")),
            (Some(":foo"), None),
            (Some("/foo::/bar"), None),
        ] {
            set(old);
            let r = verify_set_unit_path(std::slice::from_ref(&unit));
            match expected {
                None => assert_eq!(r, Err(Errno::EINVAL), "{old:?}"),
                Some(expected) => {
                    r.unwrap();
                    let path = std::env::var("SYSTEMD_UNIT_PATH").unwrap();
                    assert_eq!(path, format!("{tmp}{expected}"), "{old:?}");
                }
            }
        }

        set(saved.as_deref());
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn prepare_filename() {
        let prepare = |f| verify_prepare_filename(f, "inst");
        assert_eq!(prepare("/a/b.service").as_deref(), Ok("/a/b.service"));
        assert_eq!(prepare("/a/b@.service").as_deref(), Ok("/a/b@inst.service"));
        assert_eq!(prepare("/a/b@c.service").as_deref(), Ok("/a/b@c.service"));
        assert_eq!(prepare("/a/b.txt"), Err(Errno::EINVAL));
    }
}
