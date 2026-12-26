use crate::path_util::valid_device_node_path;
use crate::stat_util::stat_verify_device_node;
use crate::utf8::utf8_encoded_valid_unichar;
use crate::{Errno, Result};
use nix::sys::stat::stat;

pub fn allow_listed_char_for_devnode(c: u8, additional: &str) -> bool {
    c.is_ascii_alphanumeric() || b"#+-.:=@_".contains(&c) || additional.as_bytes().contains(&c)
}

/// Escapes what udev does not allow in names of symlinks below /dev/disk/.
pub fn encode_devnode_name(s: impl AsRef<[u8]>) -> String {
    let mut s = s.as_ref();
    let mut out = String::new();
    while let Some(&c) = s.first() {
        let n = match utf8_encoded_valid_unichar(s) {
            Ok(n) if n > 1 => {
                out.push_str(&String::from_utf8_lossy(&s[..n]));
                n
            }
            _ => {
                if allow_listed_char_for_devnode(c, "") {
                    out.push(c.into());
                } else {
                    out.push_str(&format!("\\x{c:02x}"));
                }
                1
            }
        };
        s = &s[n..];
    }
    out
}

/// Whether both paths are the same device, by number.
pub fn devnode_same(a: &str, b: &str) -> Result<bool> {
    if !valid_device_node_path(a) || !valid_device_node_path(b) {
        return Err(Errno::EINVAL);
    }
    let sa = stat(a)?;
    stat_verify_device_node(&sa)?;
    let sb = stat(b)?;
    stat_verify_device_node(&sb)?;
    Ok((sa.st_mode ^ sb.st_mode) & libc::S_IFMT == 0 && sa.st_rdev == sb.st_rdev)
}

#[cfg(test)]
mod tests {
    use super::*;

    // From test-device-nodes.c.
    #[test]
    fn encode() {
        for (input, expected) in [
            ("systemd sucks", "systemd\\x20sucks"),
            ("pinkiepie", "pinkiepie"),
            ("valíd\\ųtf8", "valíd\\x5cųtf8"),
            ("s/ash/ng", "s\\x2fash\\x2fng"),
            ("/", "\\x2f"),
            ("!", "\\x21"),
        ] {
            assert_eq!(encode_devnode_name(input), expected);
        }
        assert!(devnode_same("/dev/null", "/dev/null").unwrap());
        assert!(!devnode_same("/dev/null", "/dev/zero").unwrap());
        assert_eq!(devnode_same("/dev/null", "/proc/self"), Err(Errno::EINVAL));
    }
}
