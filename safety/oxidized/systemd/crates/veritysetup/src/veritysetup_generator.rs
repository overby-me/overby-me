//! systemd-veritysetup-generator: `src/veritysetup/veritysetup-generator.c`

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::io::{BufReader, ErrorKind, Write};
use std::process::ExitCode;

use sd_basic::errno::errno_of;
use sd_basic::fileio::{LONG_LINE_MAX, read_stripped_line};
use sd_basic::fstab_util::{fstab_node_to_udev_node, fstab_test_option, fstab_test_yes_no_option};
use sd_basic::hexdecoct::unhexmem;
use sd_basic::id128::Id128;
use sd_basic::parse_util::parse_boolean;
use sd_basic::path_util::path_startswith;
use sd_basic::proc_cmdline::{
    ProcCmdlineFlags, proc_cmdline_key_streq, proc_cmdline_parse, proc_cmdline_value_missing,
};
use sd_basic::specifier::specifier_escape;
use sd_basic::unit_name::{unit_name_build, unit_name_escape, unit_name_from_path};
use sd_basic::{
    Errno, Result, log_debug, log_error, log_error_errno, log_error_errno_field, log_info,
    log_warning, log_warning_errno,
};
use sd_shared::generator::{
    UnitFile, generator_add_symlink, generator_open_unit_file, generator_setup,
    generator_write_veritysetup_service_section, generator_write_veritysetup_unit_section,
};
use sd_shared::main_func::main_function;
use sd_shared::{log_error_synthetic, unit_write};

/// What the kernel command line says about the root file system, or /usr/.
#[derive(Default)]
struct SpecialDevice {
    hash: Option<String>,
    data_what: Option<String>,
    hash_what: Option<String>,
    options: Option<String>,
}

fn unit_name_failed(e: Errno) -> Errno {
    log_error_errno!(e, "Failed to generate unit name")
}

fn finish(mut f: UnitFile, what: &str) -> Result {
    f.flush()
        .map_err(|e| log_error_errno!(errno_of(&e), "Failed to write {what}"))
}

impl SpecialDevice {
    /// Partitions that follow the specification have the first and the last 128 bits of the root hash as UUIDs.
    fn determine_device(&mut self, name: &str) -> Result {
        let Some(hash) = &self.hash else {
            return Ok(());
        };
        if self.data_what.is_some() && self.hash_what.is_some() {
            return Ok(());
        }
        let m = unhexmem(hash).inspect_err(|e| {
            log_error_errno_field!(e, "Failed to parse hash: {hash}");
        })?;
        let (Some(first), Some(last)) = (m.first_chunk::<16>(), m.last_chunk::<16>()) else {
            log_debug!(
                "Root hash for {name} is shorter than 128 bits (32 characters), ignoring for discovering verity partition."
            );
            return Ok(());
        };
        let path = |uuid: &[u8; 16]| {
            format!(
                "/dev/disk/by-partuuid/{}",
                Id128 { bytes: *uuid }.to_uuid_string()
            )
        };
        let data_what = self.data_what.get_or_insert_with(|| path(first));
        let hash_what = self.hash_what.get_or_insert_with(|| path(last));
        log_info!("Using data device {data_what} and hash device {hash_what} for {name}.");
        Ok(())
    }

    fn create_special_device(&self, dest: &str, name: &str) -> Result {
        if self.hash.is_none() && self.data_what.is_none() && self.hash_what.is_none() {
            return Ok(());
        }
        let missing = |what: &str| {
            log_error_synthetic!(
                Errno::EINVAL,
                "Verity information for {name} incomplete, {what} unspecified."
            )
        };
        let roothash = self.hash.as_deref().ok_or_else(|| missing("root hash"))?;
        let data_what = self
            .data_what
            .as_deref()
            .ok_or_else(|| missing("data device"))?;
        let hash_what = self
            .hash_what
            .as_deref()
            .ok_or_else(|| missing("hash device"))?;
        let service = unit_name_build("systemd-veritysetup", Some(name), ".service")
            .map_err(unit_name_failed)?;
        log_debug!(
            "Using {name} verity data device {data_what}, hash device {hash_what}, options {}, and hash {roothash}.",
            self.options.as_deref().unwrap_or("(null)")
        );
        let u = fstab_node_to_udev_node(data_what);
        let v = fstab_node_to_udev_node(hash_what);
        let d = unit_name_from_path(&u, ".device").map_err(unit_name_failed)?;
        let e = unit_name_from_path(&v, ".device").map_err(unit_name_failed)?;

        let mut f = generator_open_unit_file(dest, Some("/proc/cmdline"), &service)?;
        generator_write_veritysetup_unit_section(&mut f, Some("/proc/cmdline"));
        unit_write!(
            &mut f,
            "Before=veritysetup.target\n\
             BindsTo={d} {e}\n\
             After={d} {e}\n"
        );
        let options = self.options.as_deref();
        generator_write_veritysetup_service_section(&mut f, name, &u, &v, Some(roothash), options);
        finish(f, &format!("file unit {service}"))?;
        generator_add_symlink(dest, "veritysetup.target", "requires", &service)
    }
}

struct Generator {
    dest: String,
    enabled: bool,
    read_veritytab: bool,
    veritytab: String,
    root: SpecialDevice,
    usr: SpecialDevice,
}

/// The root file system and /usr/ are needed until the very end, so they belong to the initrd without anybody saying so.
/// systemd-fstab-generator does the same.
fn attach_in_initrd(name: &str, options: Option<&str>) -> bool {
    fstab_test_option(options, &["x-initrd.attach"]) || matches!(name, "root" | "usr")
}

impl Generator {
    fn parse_proc_cmdline_item(&mut self, key: &str, value: Option<&str>) -> Result {
        let switch = |target: &mut bool, name: &str| match value.map_or(Ok(true), parse_boolean) {
            Ok(b) => *target = b,
            Err(_) => log_warning!(
                "Failed to parse {name}= kernel command line switch {}. Ignoring.",
                value.unwrap_or_default()
            ),
        };
        if key == "systemd.verity" {
            switch(&mut self.enabled, "verity");
            return Ok(());
        }
        if key == "veritytab" {
            switch(&mut self.read_veritytab, "veritytab");
            return Ok(());
        }
        let is = |name| proc_cmdline_key_streq(key, name);
        let target = if key == "roothash" {
            &mut self.root.hash
        } else if is("systemd.verity_root_data") {
            &mut self.root.data_what
        } else if is("systemd.verity_root_hash") {
            &mut self.root.hash_what
        } else if is("systemd.verity_root_options") {
            &mut self.root.options
        } else if key == "usrhash" {
            &mut self.usr.hash
        } else if is("systemd.verity_usr_data") {
            &mut self.usr.data_what
        } else if is("systemd.verity_usr_hash") {
            &mut self.usr.hash_what
        } else if is("systemd.verity_usr_options") {
            &mut self.usr.options
        } else {
            return Ok(());
        };
        if !proc_cmdline_value_missing(key, value) {
            *target = value.map(str::to_owned);
        }
        Ok(())
    }

    /// For a line of /etc/veritytab
    fn create_veritytab_device(
        &self,
        name: &str,
        data_device: &str,
        hash_device: &str,
        roothash: &str,
        options: Option<&str>,
    ) -> Result {
        let dest = &self.dest;
        let noauto = fstab_test_yes_no_option(options, "noauto", "auto");
        let nofail = fstab_test_yes_no_option(options, "nofail", "fail");
        let netdev = fstab_test_option(options, &["_netdev"]);
        let target = if netdev {
            "remote-veritysetup.target"
        } else {
            "veritysetup.target"
        };

        let e = unit_name_escape(name);
        let du = fstab_node_to_udev_node(data_device);
        let hu = fstab_node_to_udev_node(hash_device);
        let n = unit_name_build("systemd-veritysetup", Some(&e), ".service")
            .map_err(unit_name_failed)?;
        let dd = unit_name_from_path(&du, ".device").map_err(unit_name_failed)?;
        let hd = unit_name_from_path(&hu, ".device").map_err(unit_name_failed)?;

        let mut f = generator_open_unit_file(dest, None, &n)?;
        generator_write_veritysetup_unit_section(&mut f, Some(&self.veritytab));
        if netdev {
            unit_write!(&mut f, "After=remote-fs-pre.target\n");
        }
        // What the initrd attaches it also detaches.
        if !attach_in_initrd(name, options) {
            unit_write!(&mut f, "Conflicts=umount.target\nBefore=umount.target\n");
        }
        if !nofail {
            unit_write!(&mut f, "Before={target}\n");
        }
        let mut need_loop = false;
        for (path, unit) in [(&du, &dd), (&hu, &hd)] {
            if path_startswith(path, "/dev/").is_some() {
                unit_write!(&mut f, "BindsTo={unit}\nAfter={unit}\n");
            } else {
                unit_write!(&mut f, "RequiresMountsFor={}\n", specifier_escape(path));
                need_loop = true;
            }
        }
        if need_loop {
            // This may run before the device nodes of modules that are not loaded yet are there.
            unit_write!(
                &mut f,
                "Wants=modprobe@loop.service\nAfter=modprobe@loop.service\n"
            );
        }
        generator_write_veritysetup_service_section(
            &mut f,
            name,
            &du,
            &hu,
            Some(roothash),
            options,
        );
        finish(f, &format!("unit file {n}"))?;

        if !noauto {
            let dependency = if nofail { "wants" } else { "requires" };
            generator_add_symlink(dest, target, dependency, &n)?;
        }
        generator_add_symlink(dest, &format!("dev-mapper-{e}.device"), "requires", &n)
    }

    fn add_veritytab_devices(&self) -> Result {
        if !self.read_veritytab {
            return Ok(());
        }
        let veritytab = &self.veritytab;
        let mut f = match std::fs::File::open(veritytab) {
            Ok(f) => BufReader::new(f),
            Err(e) => {
                if e.kind() != ErrorKind::NotFound {
                    log_error_errno!(e, "Failed to open {veritytab}");
                }
                return Ok(());
            }
        };
        let mut veritytab_line = 0;
        while let Some(line) = read_stripped_line(&mut f, LONG_LINE_MAX)
            .map_err(|e| log_error_errno!(e, "Failed to read {veritytab}"))?
        {
            veritytab_line += 1;
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut fields = line.split_ascii_whitespace();
            let fields: [Option<&str>; 5] = std::array::from_fn(|_| fields.next());
            let [
                Some(name),
                Some(data_device),
                Some(hash_device),
                Some(roothash),
                options,
            ] = fields
            else {
                log_error!("Failed to parse {veritytab}:{veritytab_line}, ignoring.");
                continue;
            };
            self.create_veritytab_device(name, data_device, hash_device, roothash, options)?;
        }
        Ok(())
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "main_function() takes a function of this type"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    let directories = generator_setup(&argv)?;
    let mut g = Generator {
        dest: directories.dest,
        enabled: true,
        read_veritytab: true,
        veritytab: std::env::var("SYSTEMD_VERITYTAB").unwrap_or_else(|_| "/etc/veritytab".into()),
        root: SpecialDevice::default(),
        usr: SpecialDevice::default(),
    };
    proc_cmdline_parse(
        |key, value| g.parse_proc_cmdline_item(key, value),
        ProcCmdlineFlags::STRIP_RD_PREFIX,
    )
    .map_err(|e| log_warning_errno!(e, "Failed to parse kernel command line"))?;
    if !g.enabled {
        return Ok(0);
    }
    g.add_veritytab_devices()?;
    g.root.determine_device("root")?;
    g.usr.determine_device("usr")?;
    g.root.create_special_device(&g.dest, "root")?;
    g.usr.create_special_device(&g.dest, "usr")?;
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
