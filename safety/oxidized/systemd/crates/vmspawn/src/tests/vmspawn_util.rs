//! `src/vmspawn/test-vmspawn-util.c`, without its test of `escape_qemu_value()`, which upstream does not use either.

use std::process::Command;

use sd_basic::json::json;
use sd_basic::rm_rf::RemoveOnDrop;
use sd_basic::tmpfile_util::mkdtemp_malloc;

use super::*;

#[derive(Clone, Copy)]
enum Mapping {
    FlashSplit,
    FlashStateless,
    FlashCombined,
    Memory,
    /// Loaded like a Linux kernel.
    Kernel,
}

struct Descriptor<'a> {
    name: &'a str,
    executable: &'a str,
    format: &'a str,
    interface_type: &'a str,
    arch: &'a str,
    machine: &'a str,
    mapping: Mapping,
    features: &'a [&'a str],
}

impl Descriptor<'_> {
    fn write(&self, dir: &str) {
        let mapping = match self.mapping {
            Mapping::Memory => json!({"device": "memory", "filename": self.executable}),
            Mapping::Kernel => json!({"device": "kernel", "filename": self.executable}),
            flash => {
                let mut m = json!({
                    "device": "flash",
                    "executable": {"filename": self.executable, "format": self.format},
                });
                match flash {
                    Mapping::FlashStateless => m["mode"] = "stateless".into(),
                    Mapping::FlashCombined => m["mode"] = "combined".into(),
                    _ => {
                        m["nvram-template"] = json!({"filename": "/test/vars.fd", "format": "raw"})
                    }
                }
                m
            }
        };
        let v = json!({
            "description": self.name,
            "interface-types": [self.interface_type],
            "mapping": mapping,
            "targets": [{"architecture": self.arch, "machines": [self.machine]}],
            "features": self.features,
            "tags": [],
        });
        std::fs::write(format!("{dir}/{}", self.name), v.to_string()).unwrap();
    }
}

fn find(
    include: &[&str],
    exclude: &[&str],
    flags: FindOvmfConfigFlags,
) -> Result<(OvmfConfig, Value)> {
    let set = |l: &[&str]| l.iter().map(|s| s.to_string()).collect();
    find_ovmf_config(&set(include), &set(exclude), flags)
}

/// The search goes over directories from the environment, so the test starts itself again with another one. Everything has
/// features that do not exist and is looked for by them, so that what is installed here never matches.
#[test]
fn test_find_ovmf_config() {
    if std::env::var_os("VMSPAWN_TEST_FIRMWARE").is_some() {
        return find_in_environment();
    }
    let Ok(arch) = native_arch_as_qemu() else {
        println!("native architecture not supported by qemu, skipping");
        return;
    };
    let tmp = mkdtemp_malloc(Some("/tmp/test-vmspawn-firmware-XXXXXX")).unwrap();
    let _remove = RemoveOnDrop(Some(tmp.clone()));
    let dir = format!("{tmp}/qemu/firmware");
    std::fs::create_dir_all(&dir).unwrap();

    use Mapping::*;
    let normal = |name, executable, format, mapping, features| Descriptor {
        name,
        executable,
        format,
        interface_type: "uefi",
        arch,
        machine: QEMU_MACHINE_TYPE,
        mapping,
        features,
    };
    for d in [
        // With and without variables, in both orders
        normal(
            "00-a-stateless.json",
            "/test/a-stateless.fd",
            "raw",
            FlashStateless,
            &["vmspawn-test-a"],
        ),
        normal(
            "10-a-stateful.json",
            "/test/a-stateful.fd",
            "raw",
            FlashSplit,
            &["vmspawn-test-a"],
        ),
        normal(
            "00-b-stateful.json",
            "/test/b-stateful.fd",
            "raw",
            FlashSplit,
            &["vmspawn-test-b"],
        ),
        normal(
            "10-b-stateless.json",
            "/test/b-stateless.fd",
            "raw",
            FlashStateless,
            &["vmspawn-test-b"],
        ),
        normal(
            "00-c-qcow2.json",
            "/test/c.qcow2",
            "qcow2",
            FlashStateless,
            &["vmspawn-test-c"],
        ),
        normal(
            "10-c-raw.json",
            "/test/c.fd",
            "raw",
            FlashStateless,
            &["vmspawn-test-c"],
        ),
        normal(
            "00-m-memory.json",
            "/test/m-memory.fd",
            "raw",
            Memory,
            &["vmspawn-test-m"],
        ),
        normal(
            "00-f-combined.json",
            "/test/f-combined.fd",
            "raw",
            FlashCombined,
            &["vmspawn-test-f"],
        ),
        // Only the last one fits.
        Descriptor {
            interface_type: "bios",
            ..normal(
                "00-d-bios.json",
                "/test/d-bios.fd",
                "raw",
                FlashSplit,
                &["vmspawn-test-d"],
            )
        },
        normal(
            "05-d-kernel.json",
            "/test/d-kernel.fd",
            "raw",
            Kernel,
            &["vmspawn-test-d"],
        ),
        Descriptor {
            arch: "vmspawn-test-arch",
            ..normal(
                "10-d-arch.json",
                "/test/d-arch.fd",
                "raw",
                FlashSplit,
                &["vmspawn-test-d"],
            )
        },
        Descriptor {
            machine: "vmspawn-test-mach",
            ..normal(
                "20-d-machine.json",
                "/test/d-machine.fd",
                "raw",
                FlashSplit,
                &["vmspawn-test-d"],
            )
        },
        normal(
            "30-d-good.json",
            "/test/d-good.fd",
            "raw",
            FlashSplit,
            &["vmspawn-test-d"],
        ),
        normal(
            "00-e-both.json",
            "/test/e-both.fd",
            "raw",
            FlashSplit,
            &["vmspawn-test-e1", "vmspawn-test-e2", "secure-boot"],
        ),
        normal(
            "10-e-one.json",
            "/test/e-one.fd",
            "raw",
            FlashSplit,
            &["vmspawn-test-e1"],
        ),
    ] {
        d.write(&dir);
    }

    let test = "vmspawn_util::tests::test_find_ovmf_config";
    let output = Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture"])
        .env("XDG_CONFIG_HOME", &tmp)
        .env("VMSPAWN_TEST_FIRMWARE", "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && text.contains("1 passed"),
        "{text}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn find_in_environment() {
    const NONE: FindOvmfConfigFlags = FindOvmfConfigFlags::empty();
    const STATELESS: FindOvmfConfigFlags = FindOvmfConfigFlags::STATELESS;
    let raw = FindOvmfConfigFlags::STATELESS | FindOvmfConfigFlags::REQUIRE_RAW;
    let found = |include: &[&str], exclude: &[&str], flags, path: &str| {
        let (config, json) = find(include, exclude, flags).unwrap();
        assert_eq!(config.path, path);
        assert!(json.is_object());
        config
    };
    let missing = |include: &[&str], flags| {
        assert_eq!(find(include, &[], flags).unwrap_err(), Errno::ENOENT);
    };

    // With variables by default
    let config = found(&["vmspawn-test-a"], &[], NONE, "/test/a-stateful.fd");
    assert_eq!(config.vars.as_deref(), Some("/test/vars.fd"));
    assert_eq!(config.format.as_deref(), Some("raw"));
    assert!(!config.is_stateless());
    assert!(!config.has_feature("secure-boot"));
    let config = found(&["vmspawn-test-a"], &[], STATELESS, "/test/a-stateless.fd");
    assert_eq!(config.vars, None);
    assert!(config.is_stateless());
    found(&["vmspawn-test-b"], &[], NONE, "/test/b-stateful.fd");
    found(&["vmspawn-test-b"], &[], STATELESS, "/test/b-stateless.fd");

    let config = found(&["vmspawn-test-c"], &[], STATELESS, "/test/c.qcow2");
    assert_eq!(config.format.as_deref(), Some("qcow2"));
    found(&["vmspawn-test-c"], &[], raw, "/test/c.fd");

    // What is mapped into memory is stateless and raw.
    missing(&["vmspawn-test-m"], NONE);
    let config = found(&["vmspawn-test-m"], &[], raw, "/test/m-memory.fd");
    assert_eq!((&config.vars, &config.format), (&None, &None));
    assert_eq!(config.format(), "raw");
    assert!(config.is_stateless());

    // This one has variables, but not in a file of their own.
    missing(&["vmspawn-test-f"], NONE);
    missing(&["vmspawn-test-f"], STATELESS);

    found(&["vmspawn-test-d"], &[], NONE, "/test/d-good.fd");

    // The first one wins, unless it has something that is excluded. What is included wins over that.
    let config = found(&["vmspawn-test-e1"], &[], NONE, "/test/e-both.fd");
    assert!(config.has_feature("secure-boot"));
    let config = found(
        &["vmspawn-test-e1"],
        &["vmspawn-test-e2"],
        NONE,
        "/test/e-one.fd",
    );
    assert!(config.has_feature("vmspawn-test-e1"));
    assert!(!config.has_feature("vmspawn-test-e2"));
    let config = found(
        &["vmspawn-test-e1", "vmspawn-test-e2"],
        &["vmspawn-test-e2"],
        NONE,
        "/test/e-both.fd",
    );
    assert!(config.has_feature("vmspawn-test-e1"));
    assert!(config.has_feature("vmspawn-test-e2"));
    missing(&["vmspawn-test-e1", "vmspawn-test-nonexistent"], NONE);
}
