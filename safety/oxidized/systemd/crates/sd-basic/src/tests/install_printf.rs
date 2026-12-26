use super::*;
use crate::errno::Errno;
use crate::hostname_setup::gethostname_malloc;
use crate::id128::{id128_get_boot, sd_id128_get_machine};
use crate::install::InstallInfo;
use crate::user_util::{gid_to_name, uid_to_name};

fn print(
    scope: RuntimeScope,
    name: &str,
    default_instance: Option<&str>,
    format: &str,
) -> Result<String> {
    let mut info = InstallInfo::new(name, Some("/run/systemd/system/name.service"), None, false);
    info.default_instance = default_instance.map(Into::into);
    install_name_printf(scope, &info, format)
}

#[test]
fn units_are_named_in_different_ways() {
    for (name, default_instance, expected) in [
        (
            "name.service",
            None,
            ["name.service", "name", "name", "", "name"],
        ),
        ("a-b.service", None, ["a-b.service", "a-b", "a-b", "", "b"]),
        (
            "name@inst.service",
            None,
            ["name@inst.service", "name@inst", "name", "inst", "name"],
        ),
        (
            "name@inst.service",
            Some("def"),
            ["name@inst.service", "name@inst", "name", "inst", "name"],
        ),
        (
            "name@.service",
            None,
            ["name@.service", "name@", "name", "", "name"],
        ),
        (
            "name@.service",
            Some("def"),
            ["name@def.service", "name@def", "name", "def", "name"],
        ),
    ] {
        let printed = ["%n", "%N", "%p", "%i", "%j"]
            .map(|format| print(RuntimeScope::System, name, default_instance, format).unwrap());
        assert_eq!(printed, expected, "{name} {default_instance:?}");
    }
    assert_eq!(
        print(RuntimeScope::System, "name.service", None, "%h"),
        Err(Errno::EBADSLT)
    );
    assert_eq!(
        print(RuntimeScope::System, "name.service", None, &"x".repeat(300)),
        Err(Errno::ENAMETOOLONG)
    );
}

#[test]
fn users_depend_on_the_scope() {
    let (uid, gid) = (
        nix::unistd::getuid().as_raw(),
        nix::unistd::getgid().as_raw(),
    );
    let own = [
        gid_to_name(gid),
        gid.to_string(),
        uid_to_name(uid),
        uid.to_string(),
    ];
    for (i, format) in ["%g", "%G", "%u", "%U"].into_iter().enumerate() {
        for name in ["name.service", "name@inst.service"] {
            assert_eq!(
                print(RuntimeScope::System, name, None, format).unwrap(),
                ["root", "0", "root", "0"][i]
            );
            assert_eq!(
                print(RuntimeScope::User, name, None, format).unwrap(),
                own[i]
            );
            assert_eq!(
                print(RuntimeScope::Global, name, None, format),
                Err(Errno::EUNATCH)
            );
        }
    }
}

#[test]
fn the_system_is_identified() {
    let print = |format| print(RuntimeScope::System, "name.service", None, format);
    // These may be missing in a build environment.
    if let Ok(id) = sd_id128_get_machine() {
        assert_eq!(print("%m").unwrap(), id.to_string());
    }
    if let Ok(id) = id128_get_boot() {
        assert_eq!(print("%b").unwrap(), id.to_string());
    }
    assert_eq!(print("%H").unwrap(), gethostname_malloc());
}
