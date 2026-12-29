//! `src/vmspawn/vmspawn-qemu-config.c`: the file for QEMU's option `-readconfig`.

use sd_basic::string_util::{StringSafeFlags, string_is_safe};
use sd_basic::{Errno, Result, log_debug};

/// So that nothing that comes from outside can change the structure of the file.
fn qemu_config_identifier_valid(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
}

/// QEMU takes everything between the quotes literally, so only quotes and newlines could do harm. This is stricter.
fn qemu_config_value_valid(value: &str) -> bool {
    let flags = StringSafeFlags::ALLOW_EMPTY
        | StringSafeFlags::ALLOW_BACKSLASHES
        | StringSafeFlags::ALLOW_GLOBS;
    string_is_safe(value, flags)
}

pub fn qemu_config_key(f: &mut String, key: &str, value: &str) -> Result {
    if !qemu_config_identifier_valid(key) {
        log_debug!("QEMU config key '{key}' is not a valid identifier.");
        return Err(Errno::EINVAL);
    }
    if !qemu_config_value_valid(value) {
        log_debug!("QEMU config value '{value}' contains unsafe characters.");
        return Err(Errno::EINVAL);
    }
    f.push_str(&format!("  {key} = \"{value}\"\n"));
    Ok(())
}

pub fn qemu_config_section(
    f: &mut String,
    section_type: &str,
    id: Option<&str>,
    keys: &[(&str, &str)],
) -> Result {
    if !qemu_config_identifier_valid(section_type) {
        log_debug!("QEMU config section type '{section_type}' is not a valid identifier.");
        return Err(Errno::EINVAL);
    }
    match id {
        Some(id) if !qemu_config_identifier_valid(id) => {
            log_debug!("QEMU config section id '{id}' is not a valid identifier.");
            return Err(Errno::EINVAL);
        }
        Some(id) => f.push_str(&format!("\n[{section_type} \"{id}\"]\n")),
        None => f.push_str(&format!("\n[{section_type}]\n")),
    }
    keys.iter()
        .try_for_each(|(key, value)| qemu_config_key(f, key, value))
}

#[cfg(test)]
mod tests {
    use super::*;

    // test-vmspawn-qemu-config.c

    fn render_key(key: &str, value: &str) -> Result<String> {
        let mut f = String::new();
        qemu_config_key(&mut f, key, value).map(|()| f)
    }

    fn render_section(section_type: &str, id: Option<&str>) -> Result<String> {
        let mut f = String::new();
        qemu_config_section(&mut f, section_type, id, &[]).map(|()| f)
    }

    #[test]
    fn qemu_config_key_valid() {
        for (key, value, expected) in [
            ("readonly", "on", "  readonly = \"on\"\n"),
            (
                "confidential-guest-support",
                "snp0",
                "  confidential-guest-support = \"snp0\"\n",
            ),
        ] {
            assert_eq!(render_key(key, value).unwrap(), expected);
        }
    }

    #[test]
    fn qemu_config_value_permits_path_bytes() {
        for (key, value, expected) in [
            (
                "file",
                "/usr/share/edk2/ovmf/OVMF_CODE.fd",
                "  file = \"/usr/share/edk2/ovmf/OVMF_CODE.fd\"\n",
            ),
            (
                "file",
                "/weird/but\\legal/path",
                "  file = \"/weird/but\\legal/path\"\n",
            ),
            ("cpus", "1,sockets=1", "  cpus = \"1,sockets=1\"\n"),
        ] {
            assert_eq!(render_key(key, value).unwrap(), expected);
        }
    }

    #[test]
    fn qemu_config_value_rejects_quote_and_newline() {
        for value in ["ab\"cd", "ab\ncd"] {
            assert_eq!(render_key("file", value), Err(Errno::EINVAL), "{value:?}");
        }
    }

    #[test]
    fn qemu_config_key_name_rejects_structure() {
        for key in ["fo=o", "fo\no", "fo\"o", "fo o", "foo]", "/foo", ""] {
            assert_eq!(render_key(key, "v"), Err(Errno::EINVAL), "{key:?}");
        }
    }

    #[test]
    fn qemu_config_section_valid() {
        assert_eq!(
            render_section("drive", Some("ovmf-code")).unwrap(),
            "\n[drive \"ovmf-code\"]\n"
        );
        assert_eq!(render_section("smp-opts", None).unwrap(), "\n[smp-opts]\n");
    }

    #[test]
    fn qemu_config_section_type_rejects_structure() {
        for t in ["drive]", "dr\nive", "dr ive", "dr\"ive", ""] {
            assert_eq!(render_section(t, Some("id")), Err(Errno::EINVAL), "{t:?}");
        }
    }

    #[test]
    fn qemu_config_section_id_rejects_structure() {
        for id in ["i\"d", "i\nd", "i]d", "i\\d", ""] {
            assert_eq!(
                render_section("drive", Some(id)),
                Err(Errno::EINVAL),
                "{id:?}"
            );
        }
    }
}
