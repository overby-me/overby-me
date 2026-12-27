//! `src/core/kill.c`

use std::fmt::Write;

use sd_basic::signal_util::signal_to_string;
use sd_basic::string_table;

string_table! {
    pub enum KillMode {
        /// All processes of the unit.
        ControlGroup = "control-group",
        /// The main process only.
        Process = "process",
        /// SIGTERM to the main process, SIGKILL to all that is left.
        Mixed = "mixed",
        None = "none",
    }
}

string_table! {
    pub enum KillWhom {
        Main = "main",
        Control = "control",
        All = "all",
        // The variants that report an error if there is nothing to kill.
        MainFail = "main-fail",
        ControlFail = "control-fail",
        AllFail = "all-fail",
        Cgroup = "cgroup",
        CgroupFail = "cgroup-fail",
    }
}

#[derive(Clone, Debug)]
pub struct KillContext {
    pub kill_mode: KillMode,
    pub kill_signal: i32,
    /// 0 stands for `kill_signal`.
    pub restart_kill_signal: i32,
    pub final_kill_signal: i32,
    pub watchdog_signal: i32,
    pub send_sigkill: bool,
    pub send_sighup: bool,
}

impl Default for KillContext {
    fn default() -> Self {
        Self {
            kill_mode: KillMode::ControlGroup,
            kill_signal: libc::SIGTERM,
            restart_kill_signal: 0,
            final_kill_signal: libc::SIGKILL,
            watchdog_signal: libc::SIGABRT,
            send_sigkill: true,
            send_sighup: false,
        }
    }
}

impl KillContext {
    pub fn restart_kill_signal(&self) -> i32 {
        if self.restart_kill_signal != 0 {
            self.restart_kill_signal
        } else {
            self.kill_signal
        }
    }

    pub fn dump(&self, f: &mut String, prefix: &str) {
        let yes_no = |b| if b { "yes" } else { "no" };
        let sig = |s| signal_to_string(s);
        let _ = write!(
            f,
            "{prefix}KillMode: {}\n\
             {prefix}KillSignal: SIG{}\n\
             {prefix}RestartKillSignal: SIG{}\n\
             {prefix}FinalKillSignal: SIG{}\n\
             {prefix}SendSIGKILL: {}\n\
             {prefix}SendSIGHUP: {}\n",
            self.kill_mode,
            sig(self.kill_signal),
            sig(self.restart_kill_signal()),
            sig(self.final_kill_signal),
            yes_no(self.send_sigkill),
            yes_no(self.send_sighup),
        );
    }
}
