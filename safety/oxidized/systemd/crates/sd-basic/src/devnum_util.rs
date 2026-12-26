use crate::parse_util::safe_atou;
use crate::path_util::{path_equal, path_startswith};
use crate::string_util::{DIGITS, strspn};
use crate::{Errno, Result};

// The kernel's ideas of the sizes, which differ from glibc's.
pub const DEVNUM_MAJOR_MAX: u32 = (1 << 12) - 1;
pub const DEVNUM_MINOR_MAX: u32 = (1 << 20) - 1;

pub fn device_major_valid(x: u32) -> bool {
    x <= DEVNUM_MAJOR_MAX
}

pub fn device_minor_valid(x: u32) -> bool {
    x <= DEVNUM_MINOR_MAX
}

pub fn parse_devnum(s: &str) -> Result<libc::dev_t> {
    let n = strspn(s, DIGITS);
    if n == 0 || n > 20 || s.as_bytes().get(n) != Some(&b':') {
        return Err(Errno::EINVAL);
    }
    let (x, y) = (safe_atou(&s[..n])?, safe_atou(&s[n + 1..])?);
    if !device_major_valid(x) || !device_minor_valid(y) {
        return Err(Errno::ERANGE);
    }
    Ok(libc::makedev(x, y))
}

/// The symlink udev creates, `/dev/block/8:0`. `ENODEV` if the mode is not a device's.
pub fn device_path_make_major_minor(mode: libc::mode_t, devnum: libc::dev_t) -> Result<String> {
    let t = match mode & libc::S_IFMT {
        libc::S_IFCHR => "char",
        libc::S_IFBLK => "block",
        _ => return Err(Errno::ENODEV),
    };
    Ok(format!("/dev/{t}/{}", format_devnum(devnum)))
}

pub fn device_path_make_inaccessible(mode: libc::mode_t) -> Result<String> {
    match mode & libc::S_IFMT {
        libc::S_IFCHR => Ok("/run/systemd/inaccessible/chr".into()),
        libc::S_IFBLK => Ok("/run/systemd/inaccessible/blk".into()),
        _ => Err(Errno::ENODEV),
    }
}

pub fn device_path_make_canonical(mode: libc::mode_t, devnum: libc::dev_t) -> Result<String> {
    // There are no symlinks for our inaccessible device nodes.
    if devnum_is_zero(devnum) {
        return device_path_make_inaccessible(mode);
    }
    let p = device_path_make_major_minor(mode, devnum)?;
    Ok(crate::chase::chase(&p, None, crate::chase::ChaseFlags::empty())?.path)
}

/// The type and number if the path says them by itself, else `ENODEV`. Never goes to disk.
pub fn device_path_parse_major_minor(path: &str) -> Result<(libc::mode_t, libc::dev_t)> {
    if path_equal(path, "/run/systemd/inaccessible/chr") {
        Ok((libc::S_IFCHR, 0))
    } else if path_equal(path, "/run/systemd/inaccessible/blk") {
        Ok((libc::S_IFBLK, 0))
    } else if let Some(w) = path_startswith(path, "/dev/block/") {
        Ok((libc::S_IFBLK, parse_devnum(w)?))
    } else if let Some(w) = path_startswith(path, "/dev/char/") {
        Ok((libc::S_IFCHR, parse_devnum(w)?))
    } else {
        Err(Errno::ENODEV)
    }
}

/// Whether both definitely are the same device. 0 means unknown.
pub fn devnum_set_and_equal(a: libc::dev_t, b: libc::dev_t) -> bool {
    a == b && a != 0
}

pub fn devnum_is_zero(d: libc::dev_t) -> bool {
    libc::major(d) == 0 && libc::minor(d) == 0
}

pub fn format_devnum(d: libc::dev_t) -> String {
    format!("{}:{}", libc::major(d), libc::minor(d))
}

/// What `stat()` returns, in the encoding the kernel uses internally, e.g. for BPF.
pub fn stat_dev_to_kernel(dev: libc::dev_t) -> u32 {
    libc::major(dev) << 20 | libc::minor(dev)
}

#[cfg(test)]
#[path = "tests/devnum_util.rs"]
mod tests;
