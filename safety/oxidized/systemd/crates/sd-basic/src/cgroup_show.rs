//! `src/shared/cgroup-show.c`: prints the processes of a cgroup and those below it as a tree.

use std::io::Write;
use std::os::fd::AsFd;

use nix::fcntl::OFlag;
use nix::sys::stat::Mode;

use crate::ansi_color::{ansi_blue, ansi_grey, ansi_highlight, ansi_normal, ansi_underline};
use crate::cgroup_util::{
    CGroupFlags, cg_enumerate_processes, cg_enumerate_subgroups, cg_get_path, cg_get_root_path,
    cg_is_delegated_fd, cg_is_empty, cg_pid_get_path, cg_read_pid, cg_read_subgroup, cg_unescape,
};
use crate::env_file::parse_env_file;
use crate::errno::{Errno, Result};
use crate::escape::cescape;
use crate::glyph_util::{Glyph, glyph};
use crate::hostname_util::{ValidHostnameFlags, hostname_is_valid};
use crate::mountpoint_util::fd_to_handle_u64;
use crate::path_util::{path_extract_filename, path_join, path_startswith};
use crate::process_util::{ProcessCmdlineFlags, pid_get_cmdline, pid_is_kernel_thread};
use crate::terminal_util::columns;
use crate::xattr_util::{fgetxattr_malloc, flistxattr_malloc};

bitflags::bitflags! {
    /// The flags of upstream's `OutputFlags` that are about process trees, with the same values.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct CGroupShowFlags: u32 {
        /// Empty cgroups, too.
        const SHOW_ALL = 1 << 0;
        const FULL_WIDTH = 1 << 1;
        const KERNEL_THREADS = 1 << 10;
        const CGROUP_XATTRS = 1 << 11;
        const CGROUP_ID = 1 << 12;
    }
}

struct Show<'a> {
    out: &'a mut dyn Write,
    flags: CGroupShowFlags,
}

impl Show<'_> {
    fn print(&mut self, s: impl AsRef<str>) {
        let _ = self.out.write_all(s.as_ref().as_bytes());
    }

    /// `extra` processes get a bullet; `more` is whether something follows below them in the tree.
    fn pid_array(
        &mut self,
        mut pids: Vec<libc::pid_t>,
        prefix: &str,
        n_columns: usize,
        extra: bool,
        more: bool,
    ) {
        pids.sort_unstable();
        pids.dedup();
        let Some(last) = pids.last() else { return };
        let pid_width = last.to_string().len();

        let n_columns = if self.flags.contains(CGroupShowFlags::FULL_WIDTH) {
            None
        } else {
            // What the tree and the PID take away.
            Some(if n_columns > pid_width + 3 {
                n_columns - (pid_width + 3)
            } else {
                20
            })
        };
        for (i, pid) in pids.iter().enumerate() {
            let flags = ProcessCmdlineFlags::COMM_FALLBACK | ProcessCmdlineFlags::USE_LOCALE;
            let t = pid_get_cmdline(*pid, n_columns, flags).unwrap_or_else(|_| "n/a".into());
            let branch = if extra {
                format!("{} ", glyph(Glyph::TriangularBullet))
            } else if more || i + 1 < pids.len() {
                glyph(Glyph::TreeBranch).into()
            } else {
                glyph(Glyph::TreeRight).into()
            };
            self.print(format!(
                "{prefix}{branch}{}{pid:pid_width$} {t}{}\n",
                ansi_grey(),
                ansi_normal()
            ));
        }
    }

    fn one(&mut self, path: &str, prefix: &str, n_columns: usize, more: bool) -> Result {
        let mut f = cg_enumerate_processes(path)?;
        let mut pids = Vec::new();
        loop {
            let pid = match cg_read_pid(&mut f, CGroupFlags::empty()) {
                Ok(Some(pid)) => pid,
                // Not supported in the lower levels of a threaded domain, whose top level has all the
                // processes. The other error means that the cgroup is gone by now.
                Ok(None) | Err(Errno::EOPNOTSUPP | Errno::ENODEV) => break,
                Err(e) => return Err(e),
            };
            if !self.flags.contains(CGroupShowFlags::KERNEL_THREADS)
                && pid_is_kernel_thread(pid) == Ok(true)
            {
                continue;
            }
            pids.push(pid);
        }
        self.pid_array(pids, prefix, n_columns, false, more);
        Ok(())
    }

    fn name(&mut self, path: &str, prefix: &str, tree: Glyph) -> Result {
        let flags = OFlag::O_PATH | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_DIRECTORY;
        let fd = nix::fcntl::open(cg_get_path(path, None).as_str(), flags, Mode::empty())
            .map_err(|e| log_debug_errno!(e, "Failed to open cgroup '{path}', ignoring"))?;
        let delegate = cg_is_delegated_fd(fd.as_fd()).unwrap_or_else(|e| {
            log_debug_errno!(e, "Failed to check if cgroup is delegated, ignoring");
            false
        });
        let b = path_extract_filename(path)
            .map_err(|e| log_error_errno!(e, "Failed to extract filename from cgroup path"))?;

        let mut line = format!("{prefix}{}", glyph(tree));
        if delegate {
            line += &format!("{}{}{}", ansi_underline(), cg_unescape(&b), ansi_normal());
            line += &format!(
                " {}{}{}",
                ansi_highlight(),
                glyph(Glyph::Ellipsis),
                ansi_normal()
            );
        } else {
            line += cg_unescape(&b);
        }
        if self.flags.contains(CGroupShowFlags::CGROUP_ID) {
            match fd_to_handle_u64(fd.as_fd()) {
                Ok(id) => line += &format!(" {}(#{id}){}", ansi_grey(), ansi_normal()),
                Err(e) => {
                    log_debug_errno!(e, "Failed to determine cgroup ID of {path}, ignoring");
                }
            }
        }
        line.push('\n');
        self.print(line);

        if self.flags.contains(CGroupShowFlags::CGROUP_XATTRS) {
            let names = flistxattr_malloc(fd.as_fd()).unwrap_or_else(|e| {
                log_debug_errno!(e, "Failed to enumerate xattrs on '{path}', ignoring");
                Vec::new()
            });
            for xa in names
                .iter()
                .filter(|xa| xa.starts_with("user.") || xa.starts_with("trusted."))
            {
                let value = match fgetxattr_malloc(fd.as_fd(), xa) {
                    Ok(value) => value,
                    Err(e) => {
                        log_debug_errno!(e, "Failed to read xattr '{xa}' off '{path}', ignoring");
                        continue;
                    }
                };
                self.print(format!(
                    "{prefix}{}{} {}{}{}: {}\n",
                    if tree == Glyph::TreeBranch {
                        glyph(Glyph::TreeVertical)
                    } else {
                        "  "
                    },
                    glyph(Glyph::ArrowRight),
                    ansi_blue(),
                    cescape(xa),
                    ansi_normal(),
                    cescape(value)
                ));
            }
        }
        Ok(())
    }

    fn tree(&mut self, path: &str, prefix: &str, n_columns: usize) -> Result {
        let mut d = cg_enumerate_subgroups(path)?;
        let mut shown_pids = false;
        let mut last: Option<String> = None;
        while let Some(gn) = cg_read_subgroup(&mut d)? {
            let k = path_join(&[path, &gn]);
            if !self.flags.contains(CGroupShowFlags::SHOW_ALL) && cg_is_empty(&k) == Ok(true) {
                continue;
            }
            if !shown_pids {
                let _ = self.one(path, prefix, n_columns, true);
                shown_pids = true;
            }
            if let Some(last) = last.replace(k) {
                self.name(&last, prefix, Glyph::TreeBranch)?;
                let below = format!("{prefix}{}", glyph(Glyph::TreeVertical));
                let _ = self.tree(&last, &below, n_columns.saturating_sub(2));
            }
        }
        if !shown_pids {
            let _ = self.one(path, prefix, n_columns, last.is_some());
        }
        if let Some(last) = last {
            self.name(&last, prefix, Glyph::TreeRight)?;
            let _ = self.tree(&last, &format!("{prefix}  "), n_columns.saturating_sub(2));
        }
        Ok(())
    }

    fn extra_pids(
        &mut self,
        path: &str,
        prefix: &str,
        n_columns: usize,
        pids: &[libc::pid_t],
    ) -> Result {
        let mut outside = Vec::new();
        for pid in pids {
            if path_startswith(&cg_pid_get_path(*pid)?, path).is_none() {
                outside.push(*pid);
            }
        }
        self.pid_array(outside, prefix, n_columns, true, false);
        Ok(())
    }
}

/// Prints the tree below the cgroup, which is a path below the root cgroup or in /sys/fs/cgroup.
/// `None` for the number of columns is the width of the terminal.
pub fn show_cgroup(
    out: &mut dyn Write,
    path: &str,
    prefix: Option<&str>,
    n_columns: Option<usize>,
    flags: CGroupShowFlags,
) -> Result {
    let path = path_startswith(path, "/sys/fs/cgroup").unwrap_or(path);
    let n_columns = n_columns.unwrap_or_else(|| columns() as usize);
    Show { out, flags }.tree(path, prefix.unwrap_or_default(), n_columns)
}

/// Also lists those of the other processes that are not in the cgroup, such as the main process of a
/// service after it was moved.
pub fn show_cgroup_and_extra(
    out: &mut dyn Write,
    path: &str,
    prefix: Option<&str>,
    n_columns: Option<usize>,
    extra_pids: &[libc::pid_t],
    flags: CGroupShowFlags,
) -> Result {
    show_cgroup(out, path, prefix, n_columns, flags)?;
    let n_columns = n_columns.unwrap_or_else(|| columns() as usize);
    Show { out, flags }.extra_pids(path, prefix.unwrap_or_default(), n_columns, extra_pids)
}

/// The cgroup of a machine, or our root one, with `prefix` appended. `unit_path` asks the service
/// manager for the `ControlGroup` of a unit and logs errors.
pub fn show_cgroup_get_path_and_warn(
    machine: Option<&str>,
    prefix: Option<&str>,
    unit_path: impl FnOnce(&str) -> Result<String>,
) -> Result<String> {
    let root = if let Some(machine) = machine {
        if !hostname_is_valid(machine, ValidHostnameFlags::empty()) {
            log_error!("Machine name is not valid: {machine}");
            return Err(Errno::EINVAL);
        }
        let [unit] = parse_env_file(&format!("/run/systemd/machines/{machine}"), ["SCOPE"])
            .map_err(|e| log_error_errno!(e, "Failed to load machine data"))?;
        unit_path(&unit.unwrap_or_default())?
    } else {
        cg_get_root_path().map_err(|e| {
            if e == Errno::ENOMEDIUM {
                log_error_errno_field!( Errno::ENOMEDIUM, "Failed to get root control group path.\nNo cgroup filesystem mounted on /sys/fs/cgroup"
                );
                return e;
            }
            log_error_errno!(e, "Failed to get root control group path")
        })?
    };
    Ok(match prefix {
        Some(prefix) => path_join(&[&root, prefix]),
        None => root,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_show_cgroup() {
        let Ok(path) = cg_pid_get_path(0) else { return };
        // Other tests create and remove cgroups meanwhile, and one that is gone when its name is to
        // be shown is an error.
        let show = |path: &str, prefix, flags| {
            for _ in 0..10 {
                let mut out = Vec::new();
                match show_cgroup(&mut out, path, prefix, Some(80), flags) {
                    Err(Errno::ENOENT) => {}
                    r => return r.map(|()| String::from_utf8(out).unwrap()),
                }
            }
            Err(Errno::ENOENT)
        };
        let out = show(&path, Some("> "), CGroupShowFlags::empty()).unwrap();
        // Not every line has the prefix: line breaks in command lines are printed as they are.
        let pid = std::process::id().to_string();
        assert!(
            out.lines().any(|l| l.starts_with("> ") && l.contains(&pid)),
            "{out}"
        );

        assert!(
            !show(&cg_get_path(&path, None), None, CGroupShowFlags::FULL_WIDTH)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            show("/no/such/cgroup", None, CGroupShowFlags::empty()),
            Err(Errno::ENOENT)
        );
    }

    #[test]
    fn test_pid_array() {
        let mut out = Vec::new();
        let me = std::process::id() as libc::pid_t;
        let flags = CGroupShowFlags::empty();
        Show {
            out: &mut out,
            flags,
        }
        .pid_array(vec![me, 1, me], "", 80, false, false);
        let out = String::from_utf8(out).unwrap();
        let lines: Vec<_> = out.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(
            lines[0].starts_with(glyph(Glyph::TreeBranch))
                && lines[1].starts_with(glyph(Glyph::TreeRight))
        );
        assert!(lines[1].contains(&format!("{me} ")));
    }
}
