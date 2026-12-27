//! systemd-integritysetup-generator: `src/integritysetup/integritysetup-generator.c`

sd_basic::link_shared_library!();

mod integrity_util;

use std::ffi::OsString;
use std::io::{BufReader, ErrorKind, Write};
use std::process::ExitCode;

use sd_basic::errno::errno_of;
use sd_basic::fileio::{LONG_LINE_MAX, read_stripped_line};
use sd_basic::fstab_util::{fstab_node_to_udev_node, fstab_test_option, fstab_test_yes_no_option};
use sd_basic::path_util::path_is_absolute;
use sd_basic::specifier::specifier_escape;
use sd_basic::string_util::{empty_or_dash, empty_to_dash};
use sd_basic::unit_name::{unit_name_build, unit_name_escape, unit_name_from_path};
use sd_basic::{Errno, Result, log_error, log_error_errno};
use sd_shared::generator::{generator_add_symlink, generator_open_unit_file, generator_setup};
use sd_shared::main_func::main_function;
use sd_shared::{log_error_synthetic, unit_write};

use crate::integrity_util::parse_integrity_options;

const SYSTEMD_INTEGRITYSETUP_PATH: &str = "/usr/lib/systemd/systemd-integritysetup";

fn create_disk(
    dest: &str,
    integritytab: &str,
    name: &str,
    device: &str,
    key_file: Option<&str>,
    options: Option<&str>,
) -> Result {
    let unit_name_failed = |e| log_error_errno!(e, "Failed to generate unit name");
    let noauto = fstab_test_yes_no_option(options, "noauto", "auto");
    let nofail = fstab_test_yes_no_option(options, "nofail", "fail");
    let netdev = fstab_test_option(options, &["_netdev"]);
    let target = if netdev {
        "remote-integritysetup.target"
    } else {
        "integritysetup.target"
    };

    let e = unit_name_escape(name);
    let n = unit_name_build("systemd-integritysetup", Some(&e), ".service")
        .map_err(unit_name_failed)?;
    let dd = unit_name_from_path(device, ".device").map_err(unit_name_failed)?;

    let mut f = generator_open_unit_file(dest, None, &n)?;
    if let Some(key_file) = key_file.filter(|k| !path_is_absolute(k)) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "key file not absolute file path {key_file}"
        ));
    }
    if let Some(options) = options {
        parse_integrity_options(options)?;
    }

    // The order after systemd-udevd.service is about shutdown: detaching waits for udev to release a cookie, so udevd must
    // not be gone by then.
    unit_write!(
        &mut f,
        "[Unit]\n\
         Description=Integrity Setup for %I\n\
         Documentation=man:integritytab(5) man:systemd-integritysetup-generator(8) man:systemd-integritysetup@.service(8)\n\
         SourcePath={integritytab}\n\
         DefaultDependencies=no\n\
         IgnoreOnIsolate=true\n\
         After=integritysetup-pre.target systemd-udevd-kernel.socket systemd-udevd.service\n\
         Before=blockdev@dev-mapper-%i.target\n\
         Wants=blockdev@dev-mapper-%i.target\n\
         Conflicts=umount.target\n\
         BindsTo={dd}\n\
         After={dd}\n\
         Before=umount.target\n"
    );
    if netdev {
        unit_write!(&mut f, "After=remote-fs-pre.target\n");
    }
    if !nofail {
        unit_write!(&mut f, "Before={target}\n");
    }
    let name_escaped = specifier_escape(name);
    let key_file_escaped = key_file.map(specifier_escape);
    unit_write!(
        &mut f,
        "\n\
         [Service]\n\
         Type=oneshot\n\
         RemainAfterExit=yes\n\
         TimeoutSec=infinity\n\
         ExecStart={SYSTEMD_INTEGRITYSETUP_PATH} attach '{name_escaped}' '{device}' '{}' '{}'\n\
         ExecStop={SYSTEMD_INTEGRITYSETUP_PATH} detach '{name_escaped}'\n",
        empty_to_dash(key_file_escaped.as_deref()),
        empty_to_dash(options)
    );
    f.flush()
        .map_err(|e| log_error_errno!(errno_of(&e), "Failed to write unit file {n}"))?;

    if !noauto {
        let dependency = if nofail { "wants" } else { "requires" };
        generator_add_symlink(dest, target, dependency, &n)?;
    }
    generator_add_symlink(dest, &format!("dev-mapper-{e}.device"), "requires", &n)
}

fn add_integritytab_devices(dest: &str, integritytab: &str) -> Result {
    let mut f = match std::fs::File::open(integritytab) {
        Ok(f) => BufReader::new(f),
        Err(e) => {
            if e.kind() != ErrorKind::NotFound {
                log_error_errno!(e, "Failed to open {integritytab}");
            }
            return Ok(());
        }
    };
    let mut integritytab_line = 0;
    while let Some(line) = read_stripped_line(&mut f, LONG_LINE_MAX)
        .map_err(|e| log_error_errno!(e, "Failed to read {integritytab}"))?
    {
        integritytab_line += 1;
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split_ascii_whitespace();
        let (Some(name), Some(device_id)) = (fields.next(), fields.next()) else {
            log_error!("Failed to parse {integritytab}:{integritytab_line}, ignoring.");
            continue;
        };
        let [key_file, options] =
            [fields.next(), fields.next()].map(|s| s.filter(|s| !empty_or_dash(s)));
        create_disk(
            dest,
            integritytab,
            name,
            &fstab_node_to_udev_node(device_id),
            key_file,
            options,
        )?;
    }
    Ok(())
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "main_function() takes a function of this type"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    let directories = generator_setup(&argv)?;
    let integritytab =
        std::env::var("SYSTEMD_INTEGRITYTAB").unwrap_or_else(|_| "/etc/integritytab".into());
    add_integritytab_devices(&directories.dest, &integritytab)?;
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
