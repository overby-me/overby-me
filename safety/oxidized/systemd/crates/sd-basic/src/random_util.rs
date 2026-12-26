//! `src/basic/random-util.c`

use std::cell::Cell;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};

use nix::fcntl::OFlag;
use nix::sys::stat::Mode;

use crate::fileio::read_one_line_file;
use crate::io_util::{loop_read_exact, loop_write};
use crate::parse_util::safe_atou;
use crate::pidfd_util::pidfd_get_inode_id_self_cached;
use crate::sha256::{SHA256_DIGEST_SIZE, Sha256};
use crate::time::now;
use crate::{Errno, Result};

pub const RANDOM_POOL_SIZE_MIN: usize = 32;
pub const RANDOM_POOL_SIZE_MAX: usize = 10 * 1024 * 1024;
pub const RANDOM_EFI_SEED_SIZE: usize = 32;

/// Without real security value, but it has to be better than rand(), and nothing else is left.
fn fallback_random_bytes(p: &mut [u8]) {
    thread_local!(static COUNTER: Cell<u64> = const { Cell::new(0) });

    let mut base = Sha256::new();
    // Keeps this apart from whatever else uses AT_RANDOM.
    base.process_bytes("systemd fallback random bytes v1");
    base.process_bytes(COUNTER.replace(COUNTER.get().wrapping_add(1)).to_ne_bytes());
    base.process_bytes(now(libc::CLOCK_MONOTONIC).to_ne_bytes());
    base.process_bytes(now(libc::CLOCK_REALTIME).to_ne_bytes());
    base.process_bytes(std::process::id().to_ne_bytes());
    base.process_bytes(nix::unistd::gettid().as_raw().to_ne_bytes());
    // SAFETY: only looks up a number, 0 if there is none.
    let auxval = unsafe { libc::getauxval(libc::AT_RANDOM) } as *const [u8; 16];
    // SAFETY: NULL, or 16 random bytes that every process gets from the kernel, and that stay where they are.
    if let Some(auxval) = unsafe { auxval.as_ref() } {
        base.process_bytes(auxval);
    }
    base.process_bytes(pidfd_get_inode_id_self_cached().unwrap_or(0).to_ne_bytes());
    for (id, chunk) in p.chunks_mut(SHA256_DIGEST_SIZE).enumerate() {
        let mut ctx = base.clone();
        ctx.process_bytes((id as u64).to_ne_bytes());
        chunk.copy_from_slice(&ctx.finish()[..chunk.len()]);
    }
}

/// Random enough for most uses, but not for keys while the system is still coming up.
pub fn random_bytes(mut p: &mut [u8]) {
    while !p.is_empty() {
        // SAFETY: the buffer is valid for as many bytes as given.
        let l = unsafe { libc::getrandom(p.as_mut_ptr().cast(), p.len(), libc::GRND_INSECURE) };
        if l <= 0 {
            let fd = nix::fcntl::open(
                "/dev/urandom",
                OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY,
                Mode::empty(),
            );
            if !fd.is_ok_and(|fd| loop_read_exact(fd.as_fd(), p, false).is_ok()) {
                fallback_random_bytes(p);
            }
            return;
        }
        p = &mut p[l as usize..];
    }
}

pub fn random_bytes_allocate_iovec(n: usize) -> Vec<u8> {
    let mut v = vec![0; n];
    random_bytes(&mut v);
    v
}

/// Waits until the kernel has collected enough entropy.
pub fn crypto_random_bytes(mut p: &mut [u8]) -> Result {
    while !p.is_empty() {
        // SAFETY: the buffer is valid for as many bytes as given.
        let l = Errno::result(unsafe { libc::getrandom(p.as_mut_ptr().cast(), p.len(), 0) })?;
        if l == 0 {
            return Err(Errno::EIO);
        }
        p = &mut p[l as usize..];
    }
    Ok(())
}

pub fn crypto_random_bytes_allocate_iovec(n: usize) -> Result<Vec<u8>> {
    let mut v = vec![0; n];
    crypto_random_bytes(&mut v)?;
    Ok(v)
}

pub fn random_u64() -> u64 {
    let mut b = [0; 8];
    random_bytes(&mut b);
    u64::from_ne_bytes(b)
}

pub fn random_u32() -> u32 {
    let mut b = [0; 4];
    random_bytes(&mut b);
    u32::from_ne_bytes(b)
}

/// Uniform in `0..m`, or over all numbers if that is 0.
pub fn random_u64_range(m: u64) -> u64 {
    match m {
        0 => return random_u64(),
        1 => return 0,
        _ => {}
    }
    let remainder = u64::MAX % m;
    loop {
        let x = random_u64();
        if x < u64::MAX - remainder {
            return x % m;
        }
    }
}

pub fn random_pool_size() -> usize {
    match read_one_line_file("/proc/sys/kernel/random/poolsize").and_then(|s| safe_atou(&s)) {
        // The kernel counts in bits.
        Ok(bits) => (bits as usize / 8).clamp(RANDOM_POOL_SIZE_MIN, RANDOM_POOL_SIZE_MAX),
        Err(e) => {
            crate::log_debug_errno!(e, "Failed to read pool size from kernel");
            RANDOM_POOL_SIZE_MIN
        }
    }
}

/// Feeds the kernel's pool, by default through /dev/urandom. With `credit` the seed counts as
/// entropy. False if there was nothing to write.
pub fn random_write_entropy(fd: Option<BorrowedFd<'_>>, seed: &[u8], credit: bool) -> Result<bool> {
    const RNDADDENTROPY: libc::c_ulong = 0x4008_5203;

    if seed.is_empty() {
        return Ok(false);
    }
    let opened;
    let fd = match fd {
        Some(fd) => fd,
        None => {
            let flags = OFlag::O_WRONLY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
            opened = nix::fcntl::open("/dev/urandom", flags, Mode::empty())?;
            opened.as_fd()
        }
    };
    if !credit {
        loop_write(fd, seed)?;
        return Ok(true);
    }
    let bits = i32::try_from(seed.len())
        .ok()
        .and_then(|n| n.checked_mul(8))
        .ok_or(Errno::EOVERFLOW)?;
    // struct rand_pool_info
    let mut info = Vec::with_capacity(seed.len().div_ceil(4) + 2);
    info.push(bits as u32);
    info.push(seed.len() as u32);
    info.extend(seed.chunks(4).map(|c| {
        let mut word = [0; 4];
        word[..c.len()].copy_from_slice(c);
        u32::from_ne_bytes(word)
    }));
    // SAFETY: the structure starts with the size of the seed, which follows.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), RNDADDENTROPY as _, info.as_ptr()) })?;
    Ok(true)
}

#[cfg(test)]
#[path = "tests/random_util.rs"]
mod tests;
