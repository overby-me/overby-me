//! systemd-gpt-auto-generator: `src/gpt-auto-generator/gpt-auto-generator.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libselinux.so.1";
}

use std::ffi::OsString;
use std::io::Write;
use std::process::ExitCode;

use bitflags::bitflags;
use nix::fcntl::OFlag;
use sd_basic::blockdev_util::block_get_whole_disk;
use sd_basic::devnum_util::format_devnum;
use sd_basic::dropin::write_drop_in;
use sd_basic::efi_loader::{efi_loader_get_device_part_uuid, efi_measured_os};
use sd_basic::efivars::is_efi_boot;
use sd_basic::fileio::{WriteStringFileFlags, write_string_file};
use sd_basic::fstab_util::{fstab_has_fstype, fstab_has_mount_point_prefix_strv, fstab_has_node};
use sd_basic::gpt::PartitionDesignator;
use sd_basic::hexdecoct::unhexmem;
use sd_basic::image_policy::{IMAGE_POLICY_HOST, ImagePolicy, parse_image_policy_argument};
use sd_basic::initrd_util::in_initrd;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_WARNING};
use sd_basic::mountpoint_util::path_is_mount_point_full;
use sd_basic::parse_util::parse_boolean;
use sd_basic::proc_cmdline::{
    ProcCmdlineFlags, proc_cmdline_key_streq, proc_cmdline_parse, proc_cmdline_value_missing,
};
use sd_basic::special::{
    SPECIAL_INITRD_FS_TARGET, SPECIAL_INITRD_ROOT_FS_TARGET, SPECIAL_INITRD_USR_FS_TARGET,
    SPECIAL_LOCAL_FS_TARGET, SPECIAL_SWAP_TARGET,
};
use sd_basic::stat_util::dir_is_empty;
use sd_basic::time::{USEC_PER_SEC, Usec};
use sd_basic::unit_name::{unit_name_build, unit_name_escape, unit_name_from_path};
use sd_basic::virt::{Virtualization, detect_container};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full_errno_field, log_notice,
    log_warning, log_warning_errno,
};
use sd_device::devname_from_devnum;
use sd_dissect::blockdev_util::blockdev_get_root;
use sd_dissect::dissect_image::{
    DissectImageFlags, DissectedPartition, ImageFilter, VeritySettings, dissect_fstype_ok,
    dissect_log_error, dissect_loop_device, dissected_partition_fstype, image_filter_parse,
    partition_pick_mount_options_as_string,
};
use sd_dissect::factory_reset::{FactoryResetMode, factory_reset_mode};
use sd_dissect::loop_util::loop_device_open_from_path;
use sd_shared::generator::{
    GptAutoRoot, generator_add_symlink, generator_enable_remount_fs_service,
    generator_hook_up_growfs, generator_hook_up_pcrfs, generator_hook_up_validatefs,
    generator_open_unit_file, generator_setup, generator_write_blockdev_dependency,
    generator_write_cryptsetup_service_section, generator_write_cryptsetup_unit_section,
    generator_write_device_timeout, generator_write_fsck_deps,
    generator_write_initrd_root_device_deps, generator_write_mount_timeout,
    generator_write_veritysetup_service_section, generator_write_veritysetup_unit_section,
    parse_gpt_auto_root,
};
use sd_shared::main_func::main_function;
use sd_shared::{log_error_synthetic, unit_write};

use PartitionDesignator as P;

const LOADER_PARTITION_IDLE_USEC: Usec = 120 * USEC_PER_SEC;

bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    struct MountPointFlags: u32 {
        const RW = 1 << 0;
        const GROWFS = 1 << 1;
        const MEASURE = 1 << 2;
        const VALIDATEFS = 1 << 3;
    }
}

/// `RET_GATHER()`: goes on after an error, and keeps the first one.
fn ret_gather(ret: &mut Result, r: Result) {
    if ret.is_ok() {
        *ret = r;
    }
}

fn strextend_with_separator(s: &mut String, value: &str) {
    if !s.is_empty() {
        s.push(',');
    }
    s.push_str(value);
}

struct Generator {
    dest: String,
    dest_late: String,
    enabled: bool,
    /// None if nothing was said about it.
    auto_root: Option<GptAutoRoot>,
    auto_usr: GptAutoRoot,
    verity_settings: VeritySettings,
    swap_enabled: bool,
    root_fstype: Option<String>,
    root_options: Option<String>,
    root_rw: Option<bool>,
    usr_fstype: Option<String>,
    usr_options: Option<String>,
    image_policy: Option<ImagePolicy>,
    image_filter: Option<ImageFilter>,
}

struct Mount<'a> {
    id: &'a str,
    what: &'a str,
    where_: &'a str,
    fstype: Option<&'a str>,
    flags: MountPointFlags,
    options: &'a str,
    description: &'a str,
    /// The unit that wants it and comes after it.
    post: Option<&'a str>,
    conflicts: Option<&'a str>,
}

impl Generator {
    fn new(dest: String, dest_late: String) -> Self {
        Self {
            dest,
            dest_late,
            enabled: true,
            auto_root: None,
            auto_usr: GptAutoRoot::Off,
            verity_settings: VeritySettings::default(),
            swap_enabled: true,
            root_fstype: None,
            root_options: None,
            root_rw: None,
            usr_fstype: None,
            usr_options: None,
            image_policy: None,
            image_filter: None,
        }
    }

    /// The programs that set up such a device have timeouts of their own.
    fn write_job_timeout(&self, dmname: &str) -> Result {
        write_drop_in(
            &self.dest_late,
            dmname,
            Some(50),
            "job-timeout",
            "# Automatically generated by systemd-gpt-auto-generator\n\n\
             [Unit]\n\
             JobTimeoutSec=infinity",
        )
    }

    /// Returns the device that this makes available.
    fn add_cryptsetup(
        &self,
        id: &str,
        what: &str,
        mount_opts: Option<&str>,
        flags: MountPointFlags,
        require: bool,
    ) -> Result<String> {
        let dir = &self.dest_late;
        let name_error = |e| log_error_errno!(e, "Failed to generate unit name");
        let d = unit_name_from_path(what, ".device").map_err(name_error)?;
        let e = unit_name_escape(id);
        let n = unit_name_build("systemd-cryptsetup", Some(&e), ".service").map_err(name_error)?;

        let mut f = generator_open_unit_file(dir, None, &n)?;
        generator_write_cryptsetup_unit_section(&mut f, None);
        unit_write!(
            &mut f,
            "Before=umount.target cryptsetup.target\n\
             Conflicts=umount.target\n\
             BindsTo={d}\n\
             After={d}\n"
        );

        let mut options = (!flags.contains(MountPointFlags::RW)).then(|| "read-only".to_owned());
        let measured = efi_measured_os(LOG_WARNING);
        match measured {
            // Unlock with the TPM if there is one, see #30176.
            Ok(true) => {
                strextend_with_separator(options.get_or_insert_default(), "tpm2-device=auto")
            }
            Ok(false) => log_debug!(
                "Will not enable TPM based unlocking of volume '{id}', OS measurements are not explicitly requested and not booted via systemd-stub with measurements enabled."
            ),
            Err(_) => {}
        }
        if flags.contains(MountPointFlags::MEASURE) {
            // The volume key goes into PCR 15 only if systemd-stub has measured the kernel image, since PCRs could be
            // used for other things on systems without it.
            match measured {
                Ok(true) => strextend_with_separator(
                    options.get_or_insert_default(),
                    "tpm2-measure-pcr=yes,tpm2-measure-keyslot-nvpcr=yes",
                ),
                Ok(false) => log_debug!(
                    "Will not measure volume key of volume '{id}', as OS measurements are not explicitly requested and not booted via systemd-stub with measurements enabled."
                ),
                Err(_) => {}
            }
        }
        generator_write_cryptsetup_service_section(&mut f, id, what, None, options.as_deref());
        f.flush()
            .map_err(|e| log_error_errno!(e, "Failed to write file {n}"))?;

        generator_write_device_timeout(dir, what, mount_opts)?;
        generator_add_symlink(dir, &d, "wants", &n)?;
        let dmname = format!("dev-mapper-{e}.device");
        if require {
            generator_add_symlink(dir, "cryptsetup.target", "requires", &n)?;
            generator_add_symlink(dir, &dmname, "requires", &n)?;
        }
        if let Err(e) = self.write_job_timeout(&dmname) {
            log_warning_errno!(e, "Failed to write device timeout drop-in, ignoring");
        }
        Ok(format!("/dev/mapper/{id}"))
    }

    /// The root hash and its signature come from the properties that udev has for the partitions.
    fn add_veritysetup(
        &self,
        id: &str,
        data_what: &str,
        hash_what: &str,
        mount_opts: Option<&str>,
        flags: MountPointFlags,
    ) -> Result {
        let dir = &self.dest_late;
        let dd = unit_name_from_path(data_what, ".device")
            .map_err(|e| log_error_errno!(e, "Failed to generate data device unit name"))?;
        let dh = unit_name_from_path(hash_what, ".device")
            .map_err(|e| log_error_errno!(e, "Failed to generate hash device unit name"))?;
        let e = unit_name_escape(id);
        let n = unit_name_build("systemd-veritysetup", Some(&e), ".service")
            .map_err(|e| log_error_errno!(e, "Failed to generate unit name"))?;

        let mut f = generator_open_unit_file(dir, None, &n)?;
        generator_write_veritysetup_unit_section(&mut f, None);
        unit_write!(
            &mut f,
            "Before=veritysetup.target\nBindsTo={dd} {dh}\nAfter={dd} {dh}\n"
        );
        let mut options = "root-hash-signature=auto".to_owned();
        if flags.contains(MountPointFlags::MEASURE) {
            match efi_measured_os(LOG_WARNING) {
                Ok(true) => options.push_str(",tpm2-measure-nvpcr=yes"),
                Ok(false) => log_debug!(
                    "Will not measure root hash/signature of volume '{id}', OS measurements not explicitly requested and not booted via systemd-stub with measurements enabled."
                ),
                Err(_) => {}
            }
        }
        generator_write_veritysetup_service_section(
            &mut f,
            id,
            data_what,
            hash_what,
            None,
            Some(&options),
        );
        f.flush()
            .map_err(|e| log_error_errno!(e, "Failed to write file {n}"))?;

        generator_write_device_timeout(dir, data_what, mount_opts)?;
        generator_write_device_timeout(dir, hash_what, mount_opts)?;
        generator_add_symlink(dir, &dd, "wants", &n)?;
        generator_add_symlink(dir, &dh, "wants", &n)?;
        self.write_job_timeout(&format!("dev-mapper-{e}.device"))
            .map_err(|e| log_error_errno!(e, "Failed to write device timeout drop-in"))
    }

    /// Nothing is escaped for specifiers here: all of it comes from ourselves, and has no %.
    fn add_mount(&self, m: &Mount) -> Result {
        let dir = &self.dest_late;
        let (where_, mut fstype) = (m.where_, m.fstype);
        log_debug!(
            "Adding {where_}: {} fstype={}",
            m.what,
            fstype.unwrap_or("(any)")
        );

        let crypto_what;
        let mut what = m.what;
        if fstype == Some("crypto_LUKS") {
            // There are no timeouts in options that partition_pick_mount_options() came up with.
            crypto_what = self.add_cryptsetup(m.id, what, None, m.flags, true)?;
            what = &crypto_what;
            fstype = None;
        } else if let Some(fstype) = fstype
            && !dissect_fstype_ok(fstype)
        {
            return Err(log_error_synthetic!(
                Errno::EIDRM,
                "Refusing to automatically mount uncommon file system '{fstype}' to '{where_}'."
            ));
        }

        let (_, opts_filtered) = generator_write_device_timeout(dir, what, Some(m.options))?;
        let opts_filtered = opts_filtered.as_deref();
        let unit = unit_name_from_path(where_, ".mount")
            .map_err(|e| log_error_errno!(e, "Failed to generate unit name"))?;
        let mut f = generator_open_unit_file(dir, None, &unit)?;
        unit_write!(
            &mut f,
            "[Unit]\nDescription={}\nDocumentation=man:systemd-gpt-auto-generator(8)\n",
            m.description
        );
        if let Some(post) = m.post {
            unit_write!(&mut f, "Before={post}\n");
        }
        // Not to the late directory, although nothing is configured explicitly here: this has to take precedence over the
        // static unit for checking the root file system.
        generator_write_fsck_deps(&mut f, &self.dest, what, where_, fstype, opts_filtered)?;
        generator_write_blockdev_dependency(&mut f, what)?;
        if let Some(conflicts) = m.conflicts {
            unit_write!(&mut f, "Conflicts={conflicts}\nBefore={conflicts}\n");
        }
        unit_write!(&mut f, "\n[Mount]\nWhat={what}\nWhere={where_}\n");
        if let Some(fstype) = fstype {
            unit_write!(&mut f, "Type={fstype}\n");
        }
        if let Some(options) = opts_filtered {
            unit_write!(&mut f, "Options={options}\n");
        }
        generator_write_mount_timeout(&mut f, where_, opts_filtered)?;
        f.flush()
            .map_err(|e| log_error_errno!(e, "Failed to write unit {unit}"))?;

        if m.flags.contains(MountPointFlags::VALIDATEFS) {
            generator_hook_up_validatefs(dir, where_, m.post)?;
        }
        if m.flags.contains(MountPointFlags::GROWFS) {
            generator_hook_up_growfs(dir, where_, m.post)?;
        }
        if m.flags.contains(MountPointFlags::MEASURE) {
            generator_hook_up_pcrfs(dir, where_, m.post)?;
        }
        if let Some(post) = m.post {
            generator_add_symlink(dir, post, "requires", &unit)?;
        }
        Ok(())
    }

    fn add_partition_mount(
        &self,
        d: PartitionDesignator,
        p: &DissectedPartition,
        id: &str,
        where_: &str,
        description: &str,
    ) -> Result {
        if !p.found || path_is_busy(where_)? {
            return Ok(());
        }
        let options =
            partition_pick_mount_options_as_string(d, dissected_partition_fstype(p), p.rw, true);
        let mut flags = MountPointFlags::VALIDATEFS;
        flags.set(MountPointFlags::RW, p.rw);
        flags.set(MountPointFlags::GROWFS, p.growfs);
        // These have what makes this system different from others.
        flags.set(MountPointFlags::MEASURE, matches!(id, "root" | "var"));
        self.add_mount(&Mount {
            id,
            what: p.node.as_deref().unwrap_or_default(),
            where_,
            fstype: p.fstype.as_deref(),
            flags,
            options: &options,
            description,
            post: Some(SPECIAL_LOCAL_FS_TARGET),
            conflicts: None,
        })
    }

    fn add_partition_swap(&self, p: &DissectedPartition) -> Result {
        if !p.found || !self.swap_enabled {
            return Ok(());
        }
        // See #6192.
        if fstab_has_fstype("swap").map_err(|e| log_error_errno!(e, "Failed to parse fstab"))? {
            log_debug!("swap specified in fstab, ignoring.");
            return Ok(());
        }

        let node = p.node.as_deref().unwrap_or_default();
        let crypto_what;
        let what = if p.fstype.as_deref() == Some("crypto_LUKS") {
            crypto_what = self.add_cryptsetup("swap", node, None, MountPointFlags::RW, true)?;
            &crypto_what
        } else {
            node
        };
        log_debug!("Adding swap: {what}");
        let name = unit_name_from_path(what, ".swap")
            .map_err(|e| log_error_errno!(e, "Failed to generate unit name"))?;
        let mut f = generator_open_unit_file(&self.dest_late, None, &name)?;
        unit_write!(
            &mut f,
            "[Unit]\n\
             Description=Swap Partition\n\
             Documentation=man:systemd-gpt-auto-generator(8)\n"
        );
        generator_write_blockdev_dependency(&mut f, what)?;
        unit_write!(&mut f, "\n[Swap]\nWhat={what}\n");
        f.flush()
            .map_err(|e| log_error_errno!(e, "Failed to write unit {name}"))?;
        generator_add_symlink(&self.dest_late, SPECIAL_SWAP_TARGET, "wants", &name)
    }

    fn add_automount(&self, m: &Mount, timeout: Usec) -> Result {
        self.add_mount(m)?;
        let unit = unit_name_from_path(m.where_, ".automount")
            .map_err(|e| log_error_errno!(e, "Failed to generate unit name"))?;
        let mut f = generator_open_unit_file(&self.dest_late, None, &unit)?;
        unit_write!(
            &mut f,
            "[Unit]\n\
             Description={}\n\
             Documentation=man:systemd-gpt-auto-generator(8)\n\
             [Automount]\n\
             Where={}\n\
             TimeoutIdleSec={}\n",
            m.description,
            m.where_,
            timeout / USEC_PER_SEC
        );
        f.flush()
            .map_err(|e| log_error_errno!(e, "Failed to write unit {unit}"))?;
        generator_add_symlink(&self.dest_late, SPECIAL_LOCAL_FS_TARGET, "wants", &unit)
    }

    /// ESP and XBOOTLDR, which are only mounted while somebody uses them.
    fn add_loader_partition(
        &self,
        d: PartitionDesignator,
        p: &DissectedPartition,
        id: &str,
        where_: &str,
        description: &str,
    ) -> Result {
        let options =
            partition_pick_mount_options_as_string(d, dissected_partition_fstype(p), true, false);
        let m = Mount {
            id,
            what: p.node.as_deref().unwrap_or_default(),
            where_,
            fstype: p.fstype.as_deref(),
            flags: MountPointFlags::RW,
            options: &options,
            description,
            post: None,
            conflicts: None,
        };
        self.add_automount(&m, LOADER_PARTITION_IDLE_USEC)
    }

    fn add_partition_xbootldr(&self, p: &DissectedPartition) -> Result {
        if path_is_busy("/boot")? {
            return Ok(());
        }
        self.add_loader_partition(P::Xbootldr, p, "boot", "/boot", "Boot Loader Partition")
    }

    /// To /boot/ if nothing else is there, otherwise to /efi/.
    fn add_partition_esp(&self, p: &DissectedPartition, has_xbootldr: bool) -> Result {
        let node = p.node.as_deref().unwrap_or_default();
        match fstab_has_node(node) {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to check if fstab entry for device '{node}' exists, ignoring"
                );
            }
        }
        let (id, esp_path) = if !has_xbootldr && !path_is_busy("/boot")? {
            ("boot", "/boot")
        } else if !path_is_busy("/efi")? {
            ("efi", "/efi")
        } else {
            return Ok(());
        };
        self.add_loader_partition(P::Esp, p, id, esp_path, "EFI System Partition Automount")
    }

    /// The flag "read-only" of the root partition, which is mounted already.
    fn add_partition_root_rw(&self, p: &DissectedPartition) -> Result {
        if self.root_rw.is_some() {
            log_debug!(
                "Parameter ro/rw specified on kernel command line, not generating drop-in for systemd-remount-fs.service."
            );
            return Ok(());
        }
        if !p.rw {
            log_debug!(
                "Root partition marked read-only in GPT partition table, not generating drop-in for systemd-remount-fs.service."
            );
            return Ok(());
        }
        generator_enable_remount_fs_service(&self.dest_late)?;
        let path = format!(
            "{}/systemd-remount-fs.service.d/50-remount-rw.conf",
            self.dest_late
        );
        write_string_file(
            &path,
            "# Automatically generated by systemd-gpt-auto-generator\n\n\
             [Service]\n\
             Environment=SYSTEMD_REMOUNT_ROOT_RW=1\n",
            WriteStringFileFlags::CREATE
                | WriteStringFileFlags::NOFOLLOW
                | WriteStringFileFlags::MKDIR_0755,
        )
        .map_err(|e| log_error_errno!(e, "Failed to write drop-in file {path}"))
    }

    fn add_partition_root_growfs(&self, p: &DissectedPartition) -> Result {
        if !p.growfs {
            log_debug!(
                "Root partition not marked for growing the file system in the GPT partition table, not generating drop-in for systemd-growfs-root.service."
            );
            return Ok(());
        }
        generator_hook_up_growfs(&self.dest_late, "/", Some(SPECIAL_LOCAL_FS_TARGET))
    }

    fn add_partition_root_flags(&self, p: &DissectedPartition) -> Result {
        if !p.found {
            return Ok(());
        }
        let mut r = self.add_partition_root_growfs(p);
        ret_gather(&mut r, self.add_partition_root_rw(p));
        r
    }

    /// The link to the root device that udev creates. The plain ones appear only when factory reset is not in progress,
    /// so that a partition is not mounted that is about to be erased.
    fn root_device(&self, suffix: &str) -> String {
        let mode = self.auto_root.unwrap_or_default();
        let base = if matches!(mode, GptAutoRoot::Dissect | GptAutoRoot::DissectForce) {
            "/dev/disk/by-designator/root"
        } else {
            "/dev/gpt-auto-root"
        };
        if matches!(mode, GptAutoRoot::Force | GptAutoRoot::DissectForce) {
            match factory_reset_mode() {
                Ok(FactoryResetMode::On | FactoryResetMode::Complete) => {
                    return format!("{base}{suffix}-ignore-factory-reset");
                }
                Ok(_) => {}
                Err(e) => {
                    log_warning_errno!(
                        e,
                        "Failed to determine whether we are in factory reset mode, assuming not"
                    );
                }
            }
        }
        format!("{base}{suffix}")
    }

    fn add_root_mount(&self) -> Result {
        let where_ = if in_initrd() { "/sysroot" } else { "/" };
        match self.auto_root {
            Some(GptAutoRoot::Off) => return Ok(()),
            Some(_) => {}
            // Not a word about it: it depends on the boot loader.
            None => {
                if !is_efi_boot() {
                    log_debug!("Not an EFI boot, not creating root mount.");
                    return Ok(());
                }
                match efi_loader_get_device_part_uuid() {
                    Ok(_) => {}
                    Err(Errno::ENOENT) => {
                        log_notice!(
                            "EFI loader partition unknown, not processing {where_}.\n\
                             (The boot loader did not set EFI variable LoaderDevicePartUUID.)"
                        );
                        return Ok(());
                    }
                    Err(e) => {
                        return Err(log_error_errno!(e, "Failed to read loader partition UUID"));
                    }
                }
            }
        }

        let bdev = self.root_device("");
        let options = self.root_options.as_deref();
        if in_initrd() {
            generator_write_initrd_root_device_deps(&self.dest_late, &bdev)?;
            // Whatever of these devices appears pulls in what makes the root device out of it.
            self.add_cryptsetup(
                "root",
                &self.root_device("-luks"),
                options,
                MountPointFlags::RW | MountPointFlags::MEASURE,
                false,
            )?;
            self.add_veritysetup(
                "root",
                "/dev/disk/by-designator/root-verity-data",
                "/dev/disk/by-designator/root-verity",
                options,
                MountPointFlags::MEASURE,
            )?;
        }

        // systemd-remount-fs.service is not needed here: that is up to systemd-fstab-generator, or to
        // add_partition_root_flags() after the initrd.
        let rw = self.root_rw == Some(true);
        let mut mount_options =
            partition_pick_mount_options_as_string(P::Root, self.root_fstype.as_deref(), rw, true);
        if let Some(options) = options {
            strextend_with_separator(&mut mount_options, options);
        }
        let mut flags = MountPointFlags::MEASURE;
        flags.set(MountPointFlags::RW, rw);
        flags.set(MountPointFlags::VALIDATEFS, in_initrd());
        self.add_mount(&Mount {
            id: "root",
            what: &bdev,
            where_,
            fstype: self.root_fstype.as_deref(),
            flags,
            options: &mount_options,
            description: "Root Partition",
            post: Some(if in_initrd() {
                SPECIAL_INITRD_ROOT_FS_TARGET
            } else {
                SPECIAL_LOCAL_FS_TARGET
            }),
            conflicts: None,
        })
    }

    /// Only if asked for.
    fn add_usr_mount(&self) -> Result {
        if self.auto_usr == GptAutoRoot::Off {
            return Ok(());
        }
        let fstype = self.usr_fstype.as_deref().or(self.root_fstype.as_deref());
        let options = self.usr_options.as_deref().or(self.root_options.as_deref());
        if in_initrd() {
            self.add_cryptsetup(
                "usr",
                "/dev/disk/by-designator/usr-luks",
                options,
                MountPointFlags::RW | MountPointFlags::MEASURE,
                false,
            )?;
            self.add_veritysetup(
                "usr",
                "/dev/disk/by-designator/usr-verity-data",
                "/dev/disk/by-designator/usr-verity",
                options,
                MountPointFlags::MEASURE,
            )?;
        }

        let mut mount_options = partition_pick_mount_options_as_string(P::Usr, fstype, false, true);
        if let Some(options) = options {
            strextend_with_separator(&mut mount_options, options);
        }
        self.add_mount(&Mount {
            id: "usr",
            what: "/dev/disk/by-designator/usr",
            where_: if in_initrd() { "/sysusr/usr" } else { "/usr" },
            fstype,
            flags: MountPointFlags::empty(),
            options: &mount_options,
            description: "/usr/ Partition",
            post: Some(if in_initrd() {
                SPECIAL_INITRD_USR_FS_TARGET
            } else {
                SPECIAL_LOCAL_FS_TARGET
            }),
            conflicts: None,
        })?;
        if in_initrd() {
            log_debug!("Synthesizing entry what=/sysusr/usr where=/sysroot/usr opts=bind");
            self.add_mount(&Mount {
                id: "usr-bind",
                what: "/sysusr/usr",
                where_: "/sysroot/usr",
                fstype: None,
                flags: MountPointFlags::VALIDATEFS,
                options: "bind",
                description: "/usr/ Partition (Final)",
                post: Some(SPECIAL_INITRD_FS_TARGET),
                conflicts: None,
            })?;
        }
        Ok(())
    }

    /// For the initrd only, always at /sysefi/, and only if something pulls it in. The first use is a TPM in software that
    /// has to keep its state somewhere before there is a root file system.
    fn add_early_esp_mount(&self) -> Result {
        if !in_initrd() || !is_efi_boot() {
            return Ok(());
        }
        let options = partition_pick_mount_options_as_string(P::Esp, Some("vfat"), true, false);
        self.add_mount(&Mount {
            id: "esp",
            what: "/dev/disk/by-designator/esp",
            where_: "/sysefi/",
            fstype: Some("vfat"),
            flags: MountPointFlags::RW,
            options: &options,
            description: "EFI System Partition (Early)",
            post: None,
            conflicts: Some("initrd-switch-root.target"),
        })
    }

    /// Whether ESP and XBOOTLDR are those that were used for booting, as far as we know that.
    fn loader_partitions_wanted(
        &self,
        esp: &DissectedPartition,
        xbootldr: &DissectedPartition,
    ) -> Result<bool> {
        // Also if only one of them is configured there.
        match fstab_has_mount_point_prefix_strv(&["/boot", "/efi"]) {
            Ok(true) => {
                log_debug!(
                    "Found mount entries in the /boot/ or /efi/ hierarchies in fstab, not generating ESP or XBOOTLDR mounts."
                );
                return Ok(false);
            }
            Ok(false) => {}
            Err(e) => {
                log_debug_errno!(e, "Failed to check fstab existing paths, ignoring");
            }
        }
        if !is_efi_boot() {
            log_debug!("Not an EFI boot, skipping loader partition UUID check.");
            return Ok(true);
        }
        let loader_uuid = match efi_loader_get_device_part_uuid() {
            Ok(id) => id,
            Err(e @ Errno::ENOENT) => {
                log_full_errno_field!(
                    LOG_DEBUG,
                    e,
                    "EFI loader partition unknown, skipping ESP and XBOOTLDR mounts."
                );
                return Ok(false);
            }
            Err(e) => {
                return Err(log_debug_errno!(
                    e,
                    "Failed to read loader partition UUID, ignoring"
                ));
            }
        };
        if esp.found && esp.uuid == loader_uuid {
            return Ok(true);
        }
        if xbootldr.found && xbootldr.uuid == loader_uuid {
            log_debug!("LoaderDevicePartUUID points to XBOOTLDR partition.");
            return Ok(true);
        }
        log_debug!("LoaderDevicePartUUID points to neither ESP nor XBOOTLDR, ignoring.");
        Ok(false)
    }

    fn process_loader_partitions(
        &self,
        esp: &DissectedPartition,
        xbootldr: &DissectedPartition,
    ) -> Result {
        if !self.loader_partitions_wanted(esp, xbootldr)? {
            return Ok(());
        }
        let mut r = Ok(());
        if xbootldr.found {
            ret_gather(&mut r, self.add_partition_xbootldr(xbootldr));
        }
        if esp.found {
            ret_gather(&mut r, self.add_partition_esp(esp, xbootldr.found));
        }
        r
    }

    /// After the initrd: the other partitions, and the flags of the root partition.
    fn enumerate_partitions(&self, devnum: libc::dev_t) -> Result {
        let devnum = block_get_whole_disk(devnum).map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to get whole block device for {}",
                format_devnum(devnum)
            )
        })?;
        let devname = devname_from_devnum(libc::S_IFBLK, devnum).map_err(|e| {
            log_debug_errno!(e, "Failed to get device node of {}", format_devnum(devnum))
        })?;

        // With the lock, udevd cannot reread the partition table while we look at it, which would remove all partitions.
        let loop_device = loop_device_open_from_path(&devname, OFlag::O_RDONLY, libc::LOCK_SH)
            .map_err(|e| log_debug_errno!(e, "Failed to open {devname}"))?;
        // Without ADD_PARTITION_DEVICES and PIN_PARTITION_DEVICES: the kernel and udev shall find the devices in their own
        // time, since nothing is mounted now.
        let flags = DissectImageFlags::GPT_ONLY
            | DissectImageFlags::USR_NO_ROOT
            | DissectImageFlags::DISKSEQ_DEVNODE
            | DissectImageFlags::ALLOW_EMPTY;
        let m = match dissect_loop_device(
            &loop_device,
            Some(&self.verity_settings),
            None,
            Some(self.image_policy.as_ref().unwrap_or(&IMAGE_POLICY_HOST)),
            self.image_filter.as_ref(),
            flags,
        ) {
            Ok(m) => m,
            Err(e) => {
                let ok = e == Errno::ENOPKG;
                let e = dissect_log_error(if ok { LOG_DEBUG } else { LOG_ERR }, e, &devname, None);
                return if ok { Ok(()) } else { Err(e) };
            }
        };

        let mut r = self.add_partition_swap(m.partition(P::Swap));
        ret_gather(
            &mut r,
            self.process_loader_partitions(m.partition(P::Esp), m.partition(P::Xbootldr)),
        );
        for (d, id, where_, description) in [
            (P::Home, "home", "/home", "Home Partition"),
            (P::Srv, "srv", "/srv", "Server Data Partition"),
            (P::Var, "var", "/var", "Variable Data Partition"),
            (P::Tmp, "var-tmp", "/var/tmp", "Temporary Data Partition"),
        ] {
            ret_gather(
                &mut r,
                self.add_partition_mount(d, m.partition(d), id, where_, description),
            );
        }
        ret_gather(&mut r, self.add_partition_root_flags(m.partition(P::Root)));
        r
    }

    fn add_mounts(&self) -> Result {
        if in_initrd() {
            return Ok(());
        }
        match blockdev_get_root(LOG_ERR)? {
            Some(devno) => self.enumerate_partitions(devno),
            None => {
                log_debug!(
                    "Skipping automatic GPT dissection logic, root file system not backed by a (single) whole block device."
                );
                Ok(())
            }
        }
    }

    /// `roothash=` and `usrhash=`
    fn parse_root_hash(&mut self, key: &str, d: PartitionDesignator, value: &str) -> Result {
        self.verity_settings.designator = Some(d);
        self.verity_settings.root_hash = Vec::new();
        self.verity_settings.root_hash = unhexmem(value)
            .map_err(|e| log_error_errno!(e, "Failed to parse {key}= from kernel command line"))?;
        Ok(())
    }

    fn parse_proc_cmdline_item(&mut self, key: &str, value: Option<&str>) -> Result {
        let boolean = || value.map_or(Ok(true), parse_boolean);
        if ["systemd.gpt_auto", "rd.systemd.gpt_auto"]
            .iter()
            .any(|k| proc_cmdline_key_streq(key, k))
        {
            match boolean() {
                Ok(b) => self.enabled = b,
                Err(e) => {
                    log_warning_errno!(
                        e,
                        "Failed to parse gpt-auto switch \"{}\", ignoring",
                        value.unwrap_or_default()
                    );
                }
            }
            return Ok(());
        }
        if proc_cmdline_key_streq(key, "systemd.image_policy") {
            self.image_policy = Some(parse_image_policy_argument(value.unwrap_or_default())?);
            return Ok(());
        }
        if proc_cmdline_key_streq(key, "systemd.image_filter") {
            let value = value.unwrap_or_default();
            self.image_filter = image_filter_parse(value).inspect_err(|e| {
                log_full_errno_field!(LOG_ERR, *e, "Failed to parse image filter: {value}");
            })?;
            return Ok(());
        }
        match (key, value) {
            ("rw", None) => self.root_rw = Some(true),
            ("ro", None) => self.root_rw = Some(false),
            ("systemd.swap", _) => {
                match boolean() {
                    Ok(b) => self.swap_enabled = b,
                    Err(e) => {
                        log_warning_errno!(
                            e,
                            "Failed to parse swap switch \"{}\", ignoring",
                            value.unwrap_or_default()
                        );
                    }
                }
                if !self.swap_enabled {
                    log_debug!(
                        "Disabling swap partitions auto-detection, systemd.swap=no is defined."
                    );
                }
            }
            (
                "root" | "roothash" | "usrhash" | "rootfstype" | "rootflags" | "mount.usr"
                | "mount.usrfstype" | "mount.usrflags",
                _,
            ) => {
                if proc_cmdline_value_missing(key, value) {
                    return Ok(());
                }
                self.parse_root_item(key, value.unwrap_or_default())?;
            }
            _ => {}
        }
        Ok(())
    }

    /// `mount.usrflags=` is what remains.
    fn parse_root_item(&mut self, key: &str, value: &str) -> Result {
        match key {
            // Anything but our own names means that the root file system is configured.
            "root" => self.auto_root = Some(parse_gpt_auto_root("root=", value)),
            "roothash" => {
                self.auto_root = Some(GptAutoRoot::Off);
                log_debug!("Disabling root partition auto-detection, roothash= is set.");
                self.parse_root_hash(key, P::Root, value)?;
            }
            "usrhash" => self.parse_root_hash(key, P::Usr, value)?,
            "rootfstype" => self.root_fstype = Some(value.to_owned()),
            "rootflags" => {
                strextend_with_separator(self.root_options.get_or_insert_default(), value)
            }
            "mount.usr" => {
                self.auto_usr = parse_gpt_auto_root("mount.usr=", value);
                if matches!(
                    self.auto_usr,
                    GptAutoRoot::On | GptAutoRoot::Force | GptAutoRoot::DissectForce
                ) {
                    log_warning!(
                        "'gpt-auto', 'gpt-auto-force' and 'dissect-force' are not supported for mount.usr=. Automatically resorting to mount.usr=dissect mode instead."
                    );
                    self.auto_usr = GptAutoRoot::Dissect;
                }
            }
            "mount.usrfstype" => {
                self.usr_fstype = Some(value.to_owned()).filter(|v| !v.is_empty());
            }
            _ => strextend_with_separator(self.usr_options.get_or_insert_default(), value),
        }
        Ok(())
    }
}

/// Whether something is there already. What is mounted does not count, since generators also run during reloads.
fn path_is_busy(where_: &str) -> Result<bool> {
    match path_is_mount_point_full(where_, None, libc::AT_SYMLINK_FOLLOW) {
        // The mount unit creates it.
        Ok(true) | Err(Errno::ENOENT) => return Ok(false),
        Ok(false) => {}
        Err(e) => {
            return Err(log_warning_errno!(
                e,
                "Cannot check if \"{where_}\" is a mount point"
            ));
        }
    }
    match dir_is_empty(where_, false) {
        Err(Errno::ENOTDIR) => {
            log_debug!("\"{where_}\" is not a directory, ignoring.");
            Ok(true)
        }
        Err(e) => Err(log_warning_errno!(
            e,
            "Cannot check if \"{where_}\" is empty"
        )),
        Ok(false) => {
            log_debug!("\"{where_}\" already populated, ignoring.");
            Ok(true)
        }
        Ok(true) => Ok(false),
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the type that main_function() takes"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    let directories = generator_setup(&argv)?;
    if detect_container().is_ok_and(|v| v != Virtualization::None) {
        log_debug!("In a container, exiting.");
        return Ok(0);
    }
    let mut g = Generator::new(directories.dest, directories.late);
    let parsed = proc_cmdline_parse(
        |key, value| g.parse_proc_cmdline_item(key, value),
        ProcCmdlineFlags::empty(),
    );
    if let Err(e) = parsed {
        log_warning_errno!(e, "Failed to parse kernel command line, ignoring");
    }
    if !g.enabled {
        log_debug!("Disabled, exiting.");
        return Ok(0);
    }

    let mut r = g.add_root_mount();
    ret_gather(&mut r, g.add_usr_mount());
    ret_gather(&mut r, g.add_early_esp_mount());
    ret_gather(&mut r, g.add_mounts());
    r.map(|()| 0)
}

fn main() -> ExitCode {
    main_function(run)
}
