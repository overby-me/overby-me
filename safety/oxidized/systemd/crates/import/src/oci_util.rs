//! `src/import/oci-util.c`: names and URLs of OCI container images.

use sd_basic::architecture::Architecture;
use sd_basic::constants::conf_paths;
use sd_basic::fileio::search_and_fopen;
use sd_basic::hexdecoct::{hexchar, hexmem};
use sd_basic::parse_util::{
    SAFE_ATO_REFUSE_LEADING_WHITESPACE, SAFE_ATO_REFUSE_LEADING_ZERO, SAFE_ATO_REFUSE_PLUS_MINUS,
    safe_atou16_full,
};
use sd_basic::{Errno, Result, log_debug, log_debug_errno};
use sd_shared::dns_domain::dns_name_is_valid;
use sd_varlink::json::{self, DispatchFlags, ParseFlags, VariantType};

/// More general than the specification, which allows a separator only between letters or digits, and up to two of them.
/// But no leading dots, as those would make hidden files.
pub fn oci_image_is_valid(n: &str) -> bool {
    let mut slash = true;
    for c in n.bytes() {
        if c == b'/' {
            if slash {
                return false;
            }
            slash = true;
            continue;
        }
        let ok = c.is_ascii_lowercase() || c.is_ascii_digit() || b"_-+".contains(&c);
        if !ok && (slash || c != b'.') {
            return false;
        }
        slash = false;
    }
    !slash
}

pub fn oci_registry_is_valid(n: &str) -> bool {
    if n.is_empty() {
        return false;
    }
    let Some((host, port)) = n.split_once(':') else {
        return dns_name_is_valid(n);
    };
    if host.is_empty() || !dns_name_is_valid(host) {
        return false;
    }
    let base = 10
        | SAFE_ATO_REFUSE_LEADING_WHITESPACE
        | SAFE_ATO_REFUSE_PLUS_MINUS
        | SAFE_ATO_REFUSE_LEADING_ZERO;
    safe_atou16_full(port, base).is_ok_and(|port| port != 0)
}

/// `[a-zA-Z0-9_][a-zA-Z0-9._-]{0,127}`, as the specification says.
pub fn oci_tag_is_valid(n: &str) -> bool {
    let b = n.as_bytes();
    b.first()
        .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
        && b.len() <= 128
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(c))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OciRef {
    pub registry: Option<String>,
    pub image: String,
    pub tag: Option<String>,
}

/// `EINVAL` if it is not a valid reference.
pub fn oci_ref_parse(r: &str) -> Result<OciRef> {
    // Before the last "/" a colon starts the port number of a registry.
    let slash = r.rfind('/').unwrap_or(0);
    let (rest, tag) = match r[slash..].rfind(':') {
        Some(t) => {
            let tag = &r[slash + t + 1..];
            if !oci_tag_is_valid(tag) {
                log_debug!("OCI tag specification '{tag}' is not valid.");
                return Err(Errno::EINVAL);
            }
            (&r[..slash + t], Some(tag))
        }
        None => (r, None),
    };

    let (registry, image) = match rest.split_once('/') {
        Some((registry, image)) => {
            if !oci_registry_is_valid(registry) {
                log_debug!("OCI registry specification '{registry}' is not valid.");
                return Err(Errno::EINVAL);
            }
            (Some(registry), image)
        }
        None => (None, rest),
    };
    if !oci_image_is_valid(image) {
        // Upstream names the registry here, too.
        log_debug!(
            "OCI image specification '{}' is not valid.",
            registry.unwrap_or("(null)")
        );
        return Err(Errno::EINVAL);
    }

    Ok(OciRef {
        registry: registry.map(str::to_owned),
        image: image.to_owned(),
        tag: tag.map(str::to_owned),
    })
}

pub fn oci_ref_valid(r: &str) -> bool {
    oci_ref_parse(r).is_ok()
}

struct RegistryRules {
    default_protocol: Option<String>,
    override_registry: Option<String>,
    default_registry: Option<String>,
    override_image: Option<String>,
    short_image_prefix: Option<String>,
    default_tag: Option<String>,
}

fn is_empty(s: Option<&str>) -> bool {
    s.is_none_or(str::is_empty)
}

fn load_registry_rules(registry: Option<&str>, image: &str) -> Result<RegistryRules> {
    let mut data = RegistryRules {
        default_protocol: Some("https".into()),
        override_registry: None,
        default_registry: None,
        override_image: None,
        short_image_prefix: None,
        default_tag: Some("latest".into()),
    };

    // A registry is always respected, and the only search key.
    let name = match registry {
        Some(registry) => format!("registry.{}.oci-registry", urlescape(registry)),
        None => format!("image.{}.oci-registry", urlescape(image)),
    };
    let search = conf_paths("systemd/oci-registry");
    let mut r = search_and_fopen(&name, None, &search);
    if matches!(r, Err(Errno::ENOENT)) && is_empty(registry) {
        r = search_and_fopen("default.oci-registry", None, &search);
    }
    let (mut f, path) = match r {
        Ok(found) => found,
        Err(Errno::ENOENT) => return Ok(data),
        Err(e) => {
            return Err(log_debug_errno!(
                e,
                "Failed to find suitable OCI registry file"
            ));
        }
    };

    let v = json::parse_file(&mut f, Some(&path), ParseFlags::empty()).map_err(|e| {
        log_debug_errno!(e.errno, "Parse failure at {path}:{}:{}", e.line, e.column)
    })?;
    json::dispatch(
        &v,
        sd_varlink::dispatch_table! { RegistryRules;
            "defaultProtocol",  VariantType::String, json::dispatch_string, default_protocol,   0;
            "overrideRegistry", VariantType::String, json::dispatch_string, override_registry,  0;
            "defaultRegistry",  VariantType::String, json::dispatch_string, default_registry,   0;
            "overrideImage",    VariantType::String, json::dispatch_string, override_image,     0;
            "shortImagePrefix", VariantType::String, json::dispatch_string, short_image_prefix, 0;
            "defaultTag",       VariantType::String, json::dispatch_string, default_tag,        0;
        },
        DispatchFlags::ALLOW_EXTENSIONS,
        &mut data,
    )
    .map_err(|e| e.errno)?;
    Ok(data)
}

/// Fills in and corrects the parts of a reference as `oci-registry/registry.<registry>.oci-registry` says, or without a
/// registry `oci-registry/image.<name>.oci-registry` or `oci-registry/default.oci-registry`, in JSON:
///
/// - `defaultProtocol`: if none is known. Should be `https`, as nothing else authenticates images, or `file` for tests.
/// - `overrideRegistry`: the server to use whatever was specified, `defaultRegistry`: if none was.
/// - `overrideImage`: the name to use whatever was specified.
/// - `shortImagePrefix`: goes before names without "/", unless there is an `overrideImage`.
/// - `defaultTag`: "latest" if not configured.
///
/// `ENODATA` if there is no registry in the end.
pub fn oci_ref_normalize(
    protocol: &mut Option<String>,
    registry: &mut Option<String>,
    image: &mut String,
    tag: &mut Option<String>,
) -> Result {
    let data = load_registry_rules(registry.as_deref(), image)?;

    let new_registry = match (&data.override_registry, &data.default_registry) {
        (Some(new), _) => {
            if let Some(old) = registry.as_ref().filter(|r| !r.is_empty()) {
                log_debug!(
                    "Overriding registry to '{new}' (was '{old}') based on OCI registry database."
                );
            }
            Some(new.clone())
        }
        (None, Some(new)) if is_empty(registry.as_deref()) => Some(new.clone()),
        _ => None,
    };

    let new_image = match (data.override_image, data.short_image_prefix) {
        (Some(new), _) => {
            // Upstream names the registry here, too.
            log_debug!(
                "Overriding image to '{}' (was '{image}') based on OCI registry database.",
                data.override_registry.as_deref().unwrap_or("(null)")
            );
            Some(new)
        }
        (None, Some(prefix)) if !image.contains('/') => Some(format!("{prefix}{image}")),
        _ => None,
    };

    if new_registry.is_none() && is_empty(registry.as_deref()) {
        log_debug!("No suitable registry found.");
        return Err(Errno::ENODATA);
    }

    if data.default_protocol.is_some() && is_empty(protocol.as_deref()) {
        *protocol = data.default_protocol;
    }
    if new_registry.is_some() {
        *registry = new_registry;
    }
    if let Some(new) = new_image {
        *image = new;
    }
    if data.default_tag.is_some() && is_empty(tag.as_deref()) {
        *tag = data.default_tag;
    }
    Ok(())
}

pub fn oci_digest_string(digest: &[u8]) -> String {
    format!("sha256:{}", hexmem(digest))
}

pub fn oci_make_manifest_url(protocol: &str, repository: &str, image: &str, tag: &str) -> String {
    format!("{protocol}://{repository}/v2/{image}/manifests/{tag}")
}

pub fn oci_make_blob_url(protocol: &str, repository: &str, image: &str, digest: &[u8]) -> String {
    format!(
        "{protocol}://{repository}/v2/{image}/blobs/{}",
        oci_digest_string(digest)
    )
}

/// OCI has the names that Go has.
pub fn go_arch_from_string(s: &str) -> Option<Architecture> {
    Some(match s {
        "arm" => Architecture::Arm,
        "arm64" => Architecture::Arm64,
        "mips" => Architecture::Mips,
        "mips64" => Architecture::Mips64,
        "mips64le" => Architecture::Mips64Le,
        "mipsle" => Architecture::MipsLe,
        "ppc64" => Architecture::Ppc64,
        "ppc64le" => Architecture::Ppc64Le,
        "s390x" => Architecture::S390x,
        "386" => Architecture::X86,
        "amd64" => Architecture::X86_64,
        _ => return None,
    })
}

pub fn urlescape(s: &str) -> String {
    let mut t = String::with_capacity(s.len());
    for c in s.bytes() {
        if c.is_ascii_alphanumeric() || b".-_".contains(&c) {
            t.push(char::from(c));
        } else {
            t.push('%');
            t.push(char::from(hexchar(c >> 4)));
            t.push(char::from(hexchar(c & 15)));
        }
    }
    t
}

/// The vectors of upstream's test-oci-util.c first.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urlescape_vectors() {
        for (s, expected) in [
            ("", ""),
            ("a", "a"),
            (" ", "%20"),
            ("     ", "%20%20%20%20%20"),
            ("foo\tfoo\x07qux", "foo%09foo%07qux"),
            ("müffel", "m%c3%bcffel"),
        ] {
            assert_eq!(urlescape(s), expected);
        }
    }

    #[test]
    fn registries() {
        for s in [
            "localhost",
            "registry.example.com",
            "localhost:5000",
            "registry.example.com:443",
            "registry.io:1",
            "registry.io:65535",
        ] {
            assert!(oci_registry_is_valid(s), "{s}");
        }
        for s in [
            "localhost:0",
            "localhost:65536",
            "localhost:0x50",
            "localhost:017",
            "localhost:+80",
            "localhost: 80",
            ":5000",
            "",
        ] {
            assert!(!oci_registry_is_valid(s), "{s}");
        }
    }

    #[test]
    fn references() {
        for (s, registry, tag) in [
            ("quay.io/fedora/fedora", "quay.io", None),
            ("quay.io/fedora/fedora:latest", "quay.io", Some("latest")),
            ("quay.io:443/fedora/fedora", "quay.io:443", None),
            (
                "quay.io:443/fedora/fedora:latest",
                "quay.io:443",
                Some("latest"),
            ),
        ] {
            let r = oci_ref_parse(s).unwrap();
            assert_eq!(r.registry.as_deref(), Some(registry));
            assert_eq!(r.image, "fedora/fedora");
            assert_eq!(r.tag.as_deref(), tag);
        }

        let r = oci_ref_parse("fedora:42").unwrap();
        assert_eq!(
            (r.registry, r.image.as_str(), r.tag.as_deref()),
            (None, "fedora", Some("42"))
        );
        for s in [
            "", ":", "a:", "/a", "a/", "a//b", "A", "a/.b", ".a", "a:b:c", "a/b:-", "a_b/c d",
        ] {
            assert_eq!(oci_ref_parse(s), Err(Errno::EINVAL), "{s}");
        }
    }

    #[test]
    fn tags() {
        assert!(oci_tag_is_valid("_"));
        assert!(oci_tag_is_valid(&"a".repeat(128)));
        assert!(!oci_tag_is_valid(&"a".repeat(129)));
        assert!(!oci_tag_is_valid("-a"));
        assert!(!oci_tag_is_valid(""));
        assert!(!oci_tag_is_valid("aä"));
    }

    #[test]
    fn urls() {
        assert_eq!(
            oci_make_manifest_url("https", "quay.io", "fedora/fedora", "latest"),
            "https://quay.io/v2/fedora/fedora/manifests/latest"
        );
        assert_eq!(
            oci_make_blob_url("file", "", "a", &[0xab, 0x01]),
            "file:///v2/a/blobs/sha256:ab01"
        );
    }

    #[test]
    fn normalize_without_rules() {
        let mut protocol = None;
        let mut registry = Some("registry.idontexist.example".to_owned());
        let mut image = "foo".to_owned();
        let mut tag = Some(String::new());
        oci_ref_normalize(&mut protocol, &mut registry, &mut image, &mut tag).unwrap();
        assert_eq!(protocol.as_deref(), Some("https"));
        assert_eq!(registry.as_deref(), Some("registry.idontexist.example"));
        assert_eq!(image, "foo");
        assert_eq!(tag.as_deref(), Some("latest"));
    }
}
