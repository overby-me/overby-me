//! How one waits until udev has worked on a change of a device-mapper device, by which time its symlinks are there.
//!
//! The change carries a cookie, which the kernel puts into its event. The rules that come with the device mapper have `dmsetup
//! udevcomplete` count down the System V semaphore of that name. This has to be the same as in libdevmapper, since dmsetup is the other
//! half of it.

use sd_basic::constants::conf_paths;
use sd_basic::env_util::getenv_bool;
use sd_basic::random_util::random_u32;
use sd_basic::{Errno, Result, log_debug, log_debug_errno};

/// What the high half of the key is, by which dmsetup recognizes the semaphores
const COOKIE_MAGIC: i32 = 0x0D4D;
const FLAGS_SHIFT: u32 = 16;

/// As long as udev lets a rule take. If nobody has counted down by then, nobody will.
const TIMEOUT_SEC: u64 = 180;

bitflags::bitflags! {
    /// `DM_UDEV_*_FLAG`, which the rules see as variables.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct UdevFlags: u16 {
        const DISABLE_SUBSYSTEM_RULES = 1 << 1;
        const DISABLE_DISK_RULES = 1 << 2;
        const DISABLE_OTHER_RULES = 1 << 3;
        const DISABLE_LIBRARY_FALLBACK = 1 << 5;
        /// The device was changed on purpose. This is not one of the events that udev is asked to repeat.
        const PRIMARY_SOURCE = 1 << 6;
    }
}

/// Whether udev is there and has the rules that make `/dev/mapper/NAME`. If not, we have to.
pub fn udev_has_device_mapper_rules() -> bool {
    if getenv_bool("DM_DISABLE_UDEV") == Ok(true) || !is_there("/run/udev/control") {
        return false;
    }
    conf_paths("udev/rules.d")
        .iter()
        .any(|dir| is_there(&format!("{}/95-dm-notify.rules", dir.trim_end_matches('/'))))
}

fn is_there(path: &str) -> bool {
    nix::unistd::access(path, nix::unistd::AccessFlags::F_OK).is_ok()
}

unsafe extern "C" {
    /// The crate libc does not have it.
    fn semtimedop(
        id: libc::c_int,
        operations: *mut libc::sembuf,
        count: libc::size_t,
        timeout: *const libc::timespec,
    ) -> libc::c_int;
}

struct Semaphore(i32);

impl Semaphore {
    fn new() -> Result<(i32, Self)> {
        loop {
            // 0 stands for no cookie.
            let base = i32::from(random_u32() as u16);
            if base == 0 {
                continue;
            }
            let key = COOKIE_MAGIC << FLAGS_SHIFT | base;
            let flags = libc::IPC_CREAT | libc::IPC_EXCL | 0o600;
            // SAFETY: only integers are passed.
            match Errno::result(unsafe { libc::semget(key, 1, flags) }) {
                Ok(id) => return Ok((base, Self(id))),
                Err(Errno::EEXIST) => {}
                Err(e) => return Err(e),
            }
        }
    }

    fn add(&self, n: i16, timeout_sec: u64) -> Result {
        let mut op = libc::sembuf {
            sem_num: 0,
            sem_op: n,
            sem_flg: 0,
        };
        let timeout = libc::timespec {
            tv_sec: timeout_sec.cast_signed(),
            tv_nsec: 0,
        };
        loop {
            // SAFETY: one operation is passed, and both structures outlive the call.
            let r = unsafe { semtimedop(self.0, &raw mut op, 1, &raw const timeout) };
            match Errno::result(r) {
                Err(Errno::EINTR) => {}
                r => return r.map(drop),
            }
        }
    }
}

impl Drop for Semaphore {
    fn drop(&mut self) {
        // SAFETY: only integers are passed.
        unsafe { libc::semctl(self.0, 0, libc::IPC_RMID) };
    }
}

pub struct Cookie {
    flags: UdevFlags,
    semaphore: Option<(i32, Semaphore)>,
}

impl Cookie {
    pub fn new(flags: UdevFlags) -> Self {
        if !udev_has_device_mapper_rules() {
            return Self {
                flags: UdevFlags::PRIMARY_SOURCE | (flags - UdevFlags::DISABLE_LIBRARY_FALLBACK),
                semaphore: None,
            };
        }
        // 1 for us, so that it is not zero before we wait, and 1 for udev
        let semaphore = Semaphore::new()
            .and_then(|(base, s)| s.add(2, TIMEOUT_SEC).map(|()| (base, s)))
            .map_err(|e| log_debug_errno!(e, "Failed to make a udev cookie, not waiting for udev"))
            .ok();
        Self { flags, semaphore }
    }

    /// What the event is to carry, for `struct dm_ioctl`.
    pub fn event_nr(&self) -> u32 {
        let base = self.semaphore.as_ref().map_or(0, |(base, _)| *base);
        u32::from(self.flags.bits()) << FLAGS_SHIFT | base.cast_unsigned()
    }

    /// Returns when udev is done, or at once if the kernel has sent no event.
    pub fn wait(self, event: bool) {
        let Some((_, semaphore)) = self.semaphore else {
            return;
        };
        if !event {
            return;
        }
        let r = semaphore
            .add(-1, TIMEOUT_SEC)
            .and_then(|()| semaphore.add(0, TIMEOUT_SEC));
        match r {
            Ok(()) => {}
            Err(Errno::EAGAIN) => log_debug!(
                "udev has not confirmed the change within {}s, going on.",
                TIMEOUT_SEC
            ),
            Err(e) => {
                log_debug_errno!(e, "Failed to wait for udev, going on");
            }
        }
    }
}

#[cfg(test)]
#[path = "tests/cookie.rs"]
mod tests;
