//! For the tests of the BPF modules that run on a real kernel. The process moves itself into a cgroup
//! that the programs are attached to, so there can be only one such test at a time.

use std::fs::File;
use std::io::Write;
use std::net::{IpAddr, UdpSocket};
use std::os::fd::OwnedFd;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::cgroup_util::{cg_create, cg_get_path, cg_pid_get_path, cg_trim};
use sd_basic::errno::errno_of;
use sd_basic::mountpoint_util::path_to_handle_u64;
use sd_basic::{Errno, Result};

use crate::bpf_program::*;

static LOCK: Mutex<()> = Mutex::new(());

pub struct TestCgroup {
    path: String,
    /// `cgroup.procs` of the one before and of this one, open since a test may forbid that
    old: File,
    procs: File,
    _lock: Option<MutexGuard<'static, ()>>,
}

impl TestCgroup {
    pub fn enter(name: &str) -> Self {
        let lock = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let cgroup = Self::new(name, Some(lock));
        cgroup.join();
        cgroup
    }

    /// Two, for upstream's program and for ours. The process is in none of them yet.
    pub fn pair(name: &str) -> [Self; 2] {
        let lock = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        [
            Self::new(&format!("{name}-ours"), Some(lock)),
            Self::new(&format!("{name}-upstream"), None),
        ]
    }

    fn new(name: &str, lock: Option<MutexGuard<'static, ()>>) -> Self {
        let path = format!("/test-{name}.scope");
        cg_create(&path).unwrap();
        let procs = |path: &str| {
            let file = cg_get_path(path, Some("cgroup.procs"));
            File::options().write(true).open(file).unwrap()
        };
        Self {
            old: procs(&cg_pid_get_path(0).unwrap()),
            procs: procs(&path),
            path,
            _lock: lock,
        }
    }

    pub fn join(&self) {
        (&self.procs).write_all(b"0").unwrap();
    }

    pub fn leave(&self) {
        (&self.old).write_all(b"0").unwrap();
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn directory(&self) -> String {
        cg_get_path(&self.path, None)
    }

    pub fn open(&self) -> OwnedFd {
        open(
            self.directory().as_str(),
            OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .unwrap()
    }

    pub fn id(&self) -> u64 {
        path_to_handle_u64(&self.directory()).unwrap()
    }
}

impl Drop for TestCgroup {
    fn drop(&mut self) {
        self.leave();
        let _ = cg_trim(&self.path, true);
    }
}

pub fn errno_of_open(path: &str) -> Option<Errno> {
    std::fs::File::open(path).err().map(|e| errno_of(&e))
}

/// Sends a packet to a socket of our own. False if it does not arrive.
pub fn send_to_loopback(address: &str, size: usize) -> Result<bool> {
    let address: IpAddr = address.parse().map_err(|_| Errno::EINVAL)?;
    let receiver = UdpSocket::bind((address, 0)).map_err(|e| errno_of(&e))?;
    receiver
        .set_read_timeout(Some(Duration::from_millis(300)))
        .map_err(|e| errno_of(&e))?;
    // From the same address, since the filters for incoming packets look at that.
    let sender = UdpSocket::bind((address, 0)).map_err(|e| errno_of(&e))?;
    let to = receiver.local_addr().map_err(|e| errno_of(&e))?;
    sender
        .send_to(&vec![0; size], to)
        .map_err(|e| errno_of(&e))?;
    match receiver.recv(&mut vec![0; size]) {
        Ok(_) => Ok(true),
        Err(e) if matches!(errno_of(&e), Errno::EAGAIN) => Ok(false),
        Err(e) => Err(errno_of(&e)),
    }
}

pub fn loopback_works() -> bool {
    send_to_loopback("127.0.0.1", 1) == Ok(true)
}

/// In the BPF file system until it is dropped.
pub struct PinnedProgram(pub String);

impl PinnedProgram {
    /// Lets all packets pass, or none.
    pub fn new(name: &str, pass: bool) -> Self {
        let path = format!("/sys/fs/bpf/test-{name}");
        let _ = std::fs::remove_file(&path);
        let mut p = bpf_program_new(BPF_PROG_TYPE_CGROUP_SKB, Some("trivial")).unwrap();
        let instructions = [
            BpfInsn::mov64_imm(BPF_REG_0, i32::from(pass)),
            BpfInsn::exit(),
        ];
        bpf_program_add_instructions(&mut p, &instructions).unwrap();
        bpf_program_load_kernel(&mut p, None).unwrap();
        bpf_program_pin(p.fd().unwrap(), &path).unwrap();
        Self(path)
    }
}

impl Drop for PinnedProgram {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
