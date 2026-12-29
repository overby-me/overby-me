//! The parts of QEMU's command line and configuration file that have functions of their own in vmspawn.c.

use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};

use nix::fcntl::{AT_FDCWD, OFlag, open};
use nix::sys::stat::{Mode, fstat};
use sd_basic::architecture::{Architecture, native_architecture};
use sd_basic::copy::{CopyFlags, copy_bytes, copy_times};
use sd_basic::errno::{errno_is_not_supported, errno_of};
use sd_basic::fd_util::fd_reopen;
use sd_basic::fileio::{
    WriteDataFileFlags, WriteStringFileFlags, write_data_file_atomic_at, write_string_file_at,
};
use sd_basic::fs_util::openat_report_new;
use sd_basic::hexdecoct::{base64mem, hexmem};
use sd_basic::log::LOG_ERR;
use sd_basic::machine_credential::{
    MachineCredential, MachineCredentialContext, machine_credential_add, machine_credential_find,
};
use sd_basic::memfd_util::memfd_new;
use sd_basic::memory_util::Erased;
use sd_basic::path_util::{path_extract_filename, path_join, path_split_prefix_filename};
use sd_basic::sha256::{SHA256_DIGEST_SIZE, sha256_direct};
use sd_basic::stat_util::{fd_verify_regular, stat_verify_regular_or_block};
use sd_basic::tmpfile_util::{TmpfileCleanup, open_tmpfile_unlinkable, tempfn_random_child};
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_full_errno_field, log_notice, log_warning,
};
use sd_boot_shared::kernel_image::KernelImageType;
use sd_machine_shared::machine_util::{DiskType, ImageFormat};
use sd_shared::log_error_synthetic;

use super::options::{Args, StateMode};
use crate::vmspawn_bind_volume::{is_block_device, vmspawn_bind_volume_prepare_boot};
use crate::vmspawn_qemu_config::{qemu_config_key, qemu_config_section};
use crate::vmspawn_qmp::{DriveInfo, MachineConfig, QmpDriveFlags};
use crate::vmspawn_settings::Firmware;
use crate::vmspawn_util::{
    ARCHITECTURE_NEEDS_PCIE_ROOT_PORTS, ARCHITECTURE_SUPPORTS_FW_CFG, ARCHITECTURE_SUPPORTS_SMBIOS,
    ARCHITECTURE_SUPPORTS_SMM, KERNEL_CMDLINE_SIZE, OvmfConfig, QEMU_FW_CFG_MAX_KEY_LEN, QemuFdset,
    format_qemu_fdset_path,
};

const DISK_SERIAL_MAX_LEN_SCSI: usize = 30;
const DISK_SERIAL_MAX_LEN_NVME: usize = 20;
const DISK_SERIAL_MAX_LEN_VIRTIO_BLK: usize = 20;

/// What QEMU is started with. The descriptors stay ours.
#[derive(Default)]
pub struct QemuCommand {
    pub cmdline: Vec<String>,
    pub config: String,
    pub pass_fds: Vec<RawFd>,
}

impl QemuCommand {
    pub fn args<const N: usize>(&mut self, args: [&str; N]) {
        self.cmdline.extend(args.map(str::to_owned));
    }

    pub fn section(
        &mut self,
        section_type: &str,
        id: Option<&str>,
        keys: &[(&str, &str)],
    ) -> Result {
        qemu_config_section(&mut self.config, section_type, id, keys)
    }

    pub fn key(&mut self, key: &str, value: &str) -> Result {
        qemu_config_key(&mut self.config, key, value)
    }

    pub fn cmdline_add_fdset(&mut self, fdset: QemuFdset, fd: RawFd, opaque: &str) {
        self.args([
            "--add-fd",
            &format!("fd={fd},set={},opaque={opaque}", fdset as u32),
        ]);
        self.pass_fds.push(fd);
    }
}

/// The directory for what the guest finds in its SMBIOS tables.
pub struct SmbiosDir {
    pub fd: OwnedFd,
    pub path: String,
}

impl SmbiosDir {
    fn write(&self, name: &str, content: &str) -> Result {
        let flags = WriteStringFileFlags::CREATE
            | WriteStringFileFlags::AVOID_NEWLINE
            | WriteStringFileFlags::MODE_0600;
        write_string_file_at(self.fd.as_fd(), name, content, flags)
    }

    fn add_to(&self, cmd: &mut QemuCommand, name: &str) {
        let p = path_join(&[&self.path, name]);
        cmd.args(["-smbios", &format!("type=11,path={p}")]);
    }
}

/// SeaBIOS always has it, elsewhere it takes UEFI.
fn smbios_supported(args: &Args) -> bool {
    ARCHITECTURE_SUPPORTS_SMBIOS
        && (matches!(
            native_architecture(),
            Architecture::X86 | Architecture::X86_64
        ) || args.firmware_type == Some(Firmware::Uefi))
}

/// Puts `data` on a line of its own at the end of a credential, which need not be there yet.
pub fn append_credential(ctx: &mut MachineCredentialContext, id: &str, data: &str) -> Result {
    let Some(existing) = machine_credential_find(ctx, id) else {
        return machine_credential_add(ctx, id, data.into())
            .map_err(|e| log_error_errno!(e, "Failed to add {id} credential"));
    };
    let mut combined = existing.data.to_vec();
    if !combined.is_empty() && !combined.ends_with(b"\n") {
        combined.push(b'\n');
    }
    combined.extend_from_slice(data.as_bytes());
    if let Some(c) = ctx.credentials.iter_mut().find(|c| c.id == id) {
        *c = MachineCredential {
            id: id.to_owned(),
            data: Erased::from(combined),
        };
    }
    Ok(())
}

pub fn cmdline_add_kernel_cmdline(
    args: &Args,
    cmd: &mut QemuCommand,
    smbios: &SmbiosDir,
) -> Result {
    if args.kernel_cmdline_extra.is_empty() {
        return Ok(());
    }
    let kcl = args.kernel_cmdline_extra.join(" ");
    if kcl.len() >= KERNEL_CMDLINE_SIZE {
        return Err(log_error_synthetic!(
            Errno::E2BIG,
            "Kernel command line length ({}) exceeds the kernel's COMMAND_LINE_SIZE ({KERNEL_CMDLINE_SIZE}).",
            kcl.len()
        ));
    }
    if args
        .linux_image_type
        .is_some_and(|t| t != KernelImageType::Uki)
    {
        cmd.args(["-append", &kcl]);
        return Ok(());
    }
    if !smbios_supported(args) {
        log_warning!(
            "Cannot append extra args to kernel cmdline, native architecture doesn't support SMBIOS, ignoring."
        );
        return Ok(());
    }
    for id in [
        "io.systemd.stub.kernel-cmdline-extra",
        "io.systemd.boot.kernel-cmdline-extra",
    ] {
        smbios.write(id, &format!("{id}={kcl}")).map_err(|e| {
            log_error_errno!(e, "Failed to write smbios kernel command line to file")
        })?;
        smbios.add_to(cmd, id);
    }
    Ok(())
}

/// Some go to the command line of the kernel instead, so that one has to come later.
pub fn cmdline_add_credentials(
    args: &mut Args,
    cmd: &mut QemuCommand,
    smbios: &SmbiosDir,
) -> Result {
    let smbios_supported = smbios_supported(args);
    for cred in &args.credentials.credentials {
        let id = &cred.id;
        let b64 = Erased::from(base64mem(&*cred.data).into_bytes());
        let b64 = String::from_utf8_lossy(&b64);

        if smbios_supported {
            smbios
                .write(id, &format!("io.systemd.credential.binary:{id}={b64}"))
                .map_err(|e| log_error_errno!(e, "Failed to write smbios credential file"))?;
            smbios.add_to(cmd, id);
            continue;
        }
        if ARCHITECTURE_SUPPORTS_FW_CFG {
            let key = format!("opt/io.systemd.credentials/{id}");
            if key.len() <= QEMU_FW_CFG_MAX_KEY_LEN {
                write_data_file_atomic_at(
                    smbios.fd.as_fd(),
                    id,
                    &cred.data,
                    WriteDataFileFlags::MODE_0400,
                )
                .map_err(|e| log_error_errno!(e, "Failed to write fw_cfg credential file"))?;
                let p = path_join(&[&smbios.path, id]);
                cmd.args(["-fw_cfg", &format!("name={key},file={p}")]);
                continue;
            }
            log_notice!(
                "fw_cfg key '{key}' exceeds {QEMU_FW_CFG_MAX_KEY_LEN} character limit, passing credential via kernel \
                 command line. Note that this will make literal credentials readable to unprivileged userspace."
            );
            if args.linux_image_type.is_none() {
                return Err(log_error_synthetic!(
                    Errno::E2BIG,
                    "Cannot pass credential '{id}' to VM, fw_cfg key exceeds {QEMU_FW_CFG_MAX_KEY_LEN} character limit \
                     and no kernel for direct boot specified."
                ));
            }
        } else if args.linux_image_type.is_some() {
            log_notice!(
                "Both SMBIOS and fw_cfg are not supported, passing credential via kernel command line. Note that this \
                 will make literal credentials readable to unprivileged userspace."
            );
        } else {
            return Err(log_error_synthetic!(
                Errno::EOPNOTSUPP,
                "Cannot pass credential '{id}' to VM, native architecture doesn't support SMBIOS or fw_cfg and no kernel \
                 for direct boot specified."
            ));
        }
        args.kernel_cmdline_extra
            .push(format!("systemd.set_credential_binary={id}:{b64}"));
    }
    Ok(())
}

pub fn cmdline_add_smbios11(args: &Args, cmd: &mut QemuCommand, smbios: &SmbiosDir) -> Result {
    if args.smbios11.is_empty() {
        return Ok(());
    }
    if !smbios_supported(args) {
        log_warning!(
            "Cannot issue SMBIOS Type #11 strings, native architecture doesn't support SMBIOS, ignoring."
        );
        return Ok(());
    }
    for i in &args.smbios11 {
        let p = tempfn_random_child(Some(&smbios.path), Some("smbios11"))?;
        let name = path_extract_filename(&p)?;
        smbios
            .write(&name, i)
            .map_err(|e| log_error_errno!(e, "Failed to write smbios data to smbios file {p}"))?;
        smbios.add_to(cmd, &name);
    }
    Ok(())
}

/// A path next to the image or directory.
pub fn make_sidecar_path(args: &Args, suffix: &str) -> Result<String> {
    let p = args.image.as_deref().or(args.directory.as_deref());
    let p = p.unwrap_or_default();
    let (parent, filename, _) = path_split_prefix_filename(p).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to extract parent directory and filename from '{p}'"
        )
    })?;
    let filename = filename + suffix;
    Ok(match parent {
        Some(parent) => path_join(&[&parent, &filename]),
        None => filename,
    })
}

/// The variables of the firmware, open for writing and for reading: QEMU's block layer first opens a file read-only, and wants
/// to find a descriptor that fits.
pub struct OvmfVars {
    _fds: [OwnedFd; 2],
}

fn open_ovmf_vars(args: &Args, vars_source: &str) -> Result<OwnedFd> {
    let mut cleanup = TmpfileCleanup::new(AT_FDCWD, None);
    let (vars_fd, newly_created) = match &args.efi_nvram_state_path {
        Some(path) => {
            let flags = OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_CLOEXEC;
            let (fd, new) = openat_report_new(AT_FDCWD, path, flags, 0o600)
                .map_err(|e| log_error_errno!(e, "Failed to open file for OVMF vars at {path}"))?;
            if new {
                cleanup = TmpfileCleanup::new(AT_FDCWD, Some(path.clone()));
            }
            fd_verify_regular(fd.as_fd()).map_err(|e| {
                log_error_errno!(e, "Not a regular file for OVMF variables at {path}")
            })?;
            (fd, new)
        }
        None => {
            let fd =
                open_tmpfile_unlinkable(None, OFlag::O_RDWR | OFlag::O_CLOEXEC).map_err(|e| {
                    log_error_errno!(e, "Failed to create temporary file for OVMF vars")
                })?;
            (fd, true)
        }
    };
    if newly_created {
        let source = File::open(vars_source).map_err(|e| {
            log_error_errno!(errno_of(&e), "Failed to open OVMF vars file {vars_source}")
        })?;
        copy_bytes(
            source.as_fd(),
            vars_fd.as_fd(),
            u64::MAX,
            CopyFlags::empty(),
        )
        .map_err(|e| log_error_errno!(e, "Failed to copy OVMF vars file {vars_source}"))?;
        // Not every file system has all of them.
        let _ = copy_times(source.as_fd(), vars_fd.as_fd(), CopyFlags::empty());
    }
    cleanup.disarm();
    Ok(vars_fd)
}

/// Firmware in flash. What this returns has to stay until QEMU has started.
pub fn cmdline_add_ovmf(
    args: &mut Args,
    cmd: &mut QemuCommand,
    ovmf_config: &OvmfConfig,
) -> Result<Option<OvmfVars>> {
    cmd.section(
        "drive",
        Some("ovmf-code"),
        &[
            ("if", "pflash"),
            ("format", ovmf_config.format()),
            ("readonly", "on"),
            ("file", &ovmf_config.path),
        ],
    )?;
    let vars_source = args
        .efi_nvram_template
        .as_ref()
        .or(ovmf_config.vars.as_ref());
    let Some(vars_source) = vars_source.cloned() else {
        return Ok(None);
    };

    if args.efi_nvram_state_mode == StateMode::Auto && !args.ephemeral {
        let path = make_sidecar_path(args, ".efinvramstate")?;
        log_debug!("Storing EFI NVRAM state persistently under '{path}'.");
        args.efi_nvram_state_path = Some(path);
    }
    let writable = open_ovmf_vars(args, &vars_source)?;
    let read_only = fd_reopen(writable.as_fd(), OFlag::O_RDONLY | OFlag::O_CLOEXEC)
        .map_err(|e| log_error_errno!(e, "Failed to reopen OVMF vars file read-only"))?;
    let fds = [writable, read_only];
    for fd in &fds {
        cmd.cmdline_add_fdset(QemuFdset::EfiVars, fd.as_raw_fd(), "efi-vars");
    }

    // Only the firmware may write the variables then, not the operating system, which could replace the keys of Secure Boot
    // otherwise. Firmware without support for SMM could not write them either.
    if ARCHITECTURE_SUPPORTS_SMM && ovmf_config.has_feature("requires-smm") {
        cmd.section(
            "global",
            None,
            &[
                ("driver", "cfi.pflash01"),
                ("property", "secure"),
                ("value", "on"),
            ],
        )?;
    }
    cmd.section(
        "drive",
        Some("ovmf-vars"),
        &[
            ("file", &format_qemu_fdset_path(QemuFdset::EfiVars)),
            ("if", "pflash"),
            ("format", ovmf_config.format()),
        ],
    )?;
    Ok(Some(OvmfVars { _fds: fds }))
}

/// Serial numbers are short. A name that is too long is replaced by the start of its hash.
fn disk_serial(filename: &str, max_len: usize) -> String {
    const {
        assert!(
            DISK_SERIAL_MAX_LEN_SCSI <= SHA256_DIGEST_SIZE * 2,
            "a hash is long enough"
        );
    }
    if filename.len() <= max_len {
        return filename.to_owned();
    }
    hexmem(&sha256_direct(filename)[..max_len / 2])
}

fn drive_info(
    path: &str,
    format: ImageFormat,
    dt: DiskType,
    read_only: bool,
    irregular: impl FnOnce(Errno) -> Errno,
) -> Result<DriveInfo> {
    let filename = path_extract_filename(path)
        .map_err(|e| log_error_errno!(e, "Failed to extract filename from path '{path}'"))?;
    let (serial_max, is_cdrom) = match dt {
        DiskType::VirtioBlk => (DISK_SERIAL_MAX_LEN_VIRTIO_BLK, false),
        DiskType::VirtioScsi => (DISK_SERIAL_MAX_LEN_SCSI, false),
        DiskType::Nvme => (DISK_SERIAL_MAX_LEN_NVME, false),
        DiskType::VirtioScsiCdrom => (DISK_SERIAL_MAX_LEN_SCSI, true),
    };

    let mode = if read_only || is_cdrom {
        OFlag::O_RDONLY
    } else {
        OFlag::O_RDWR
    };
    let fd = open(
        path,
        mode | OFlag::O_CLOEXEC | OFlag::O_NOCTTY,
        Mode::empty(),
    )
    .map_err(|e| log_error_errno!(e, "Failed to open '{path}'"))?;
    let st = fstat(&fd).map_err(|e| log_error_errno!(e, "Failed to stat '{path}'"))?;
    stat_verify_regular_or_block(&st).map_err(irregular)?;

    let mut d = DriveInfo::new(path, format.as_str(), dt, fd);
    d.serial = Some(disk_serial(&filename, serial_max));
    d.flags.set(QmpDriveFlags::READ_ONLY, is_cdrom);
    d.flags
        .set(QmpDriveFlags::BLOCK_DEVICE, is_block_device(&st));
    Ok(d)
}

fn prepare_primary_drive(args: &Args, runtime_dir: &str) -> Result<Option<DriveInfo>> {
    let Some(image) = &args.image else {
        return Ok(None);
    };
    let mut d = drive_info(
        image,
        args.image_format,
        args.image_disk_type,
        args.ephemeral,
        |e| {
            log_full_errno_field!(
                LOG_ERR,
                e,
                "Expected regular file or block device for image: {image}"
            )
        },
    )?;
    let read_only = d.flags.contains(QmpDriveFlags::READ_ONLY);
    d.flags
        .set(QmpDriveFlags::DISCARD, args.discard_disk && !read_only);
    d.flags |= QmpDriveFlags::BOOT;

    // QEMU formats it, so it does not need a name.
    if args.ephemeral && !read_only {
        let flags = OFlag::O_TMPFILE | OFlag::O_RDWR | OFlag::O_CLOEXEC;
        let overlay_fd = match open(runtime_dir, flags, Mode::from_bits_truncate(0o600)) {
            Err(e) if errno_is_not_supported(e) => memfd_new(Some("vmspawn-overlay"))
                .map_err(|e| log_error_errno!(e, "Failed to create ephemeral overlay via memfd"))?,
            r => r.map_err(|e| {
                log_error_errno!(e, "Failed to create ephemeral overlay in '{runtime_dir}'")
            })?,
        };
        d.overlay_fd = Some(overlay_fd);
        d.flags |= QmpDriveFlags::NO_FLUSH;
        d.grow_to = args.grow_image;
    }
    Ok(Some(d))
}

fn prepare_extra_drives(args: &Args, drives: &mut Vec<DriveInfo>) -> Result {
    for drive in &args.extra_drives {
        let path = &drive.path;
        let dt = drive.disk_type.unwrap_or(args.image_disk_type);
        let mut d = drive_info(path, drive.format, dt, false, |e| {
            log_full_errno_field!(
                LOG_ERR,
                e,
                "Expected regular file or block device, not '{path}'."
            )
        })?;
        if d.flags.contains(QmpDriveFlags::BLOCK_DEVICE) && drive.format == ImageFormat::Qcow2 {
            return Err(log_error_synthetic!(
                Errno::EOPNOTSUPP,
                "Block device '{path}' cannot be used with 'qcow2' format, only 'raw' is supported."
            ));
        }
        d.flags |= QmpDriveFlags::NO_FLUSH;
        drives.push(d);
    }
    Ok(())
}

/// Each device that is not SCSI gets one of the ports that are in the configuration file. The controller for SCSI takes one of
/// the spare ones when it is needed.
fn assign_pcie_ports(c: &mut MachineConfig) {
    if !ARCHITECTURE_NEEDS_PCIE_ROOT_PORTS {
        return;
    }
    let mut ports = (0..).map(|i| format!("vmspawn-pcieport-{i}"));
    for d in c.drives.iter_mut().filter(|d| !d.is_scsi()) {
        d.pcie_port = ports.next();
    }
    if c.network.is_some() {
        c.network_pcie_port = ports.next();
    }
    for v in &mut c.virtiofs {
        v.pcie_port = ports.next();
    }
    if let Some(vsock) = &mut c.vsock {
        vsock.pcie_port = ports.next();
    }
}

/// Opens all disks. QEMU only gets descriptors, and needs no access to the file system.
pub fn prepare_device_info(args: &Args, runtime_dir: &str, c: &mut MachineConfig) -> Result {
    c.drives.extend(prepare_primary_drive(args, runtime_dir)?);
    prepare_extra_drives(args, &mut c.drives)?;
    vmspawn_bind_volume_prepare_boot(args.runtime_scope, &args.bind_volumes, &mut c.drives)?;
    assign_pcie_ports(c);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serial_numbers() {
        assert_eq!(disk_serial("image.raw", 20), "image.raw");
        assert_eq!(disk_serial("01234567890123456789", 20).len(), 20);
        // echo -n 012345678901234567890 | sha256sum
        assert_eq!(
            disk_serial("012345678901234567890", 20),
            "213af9ab1cf5f1145590"
        );
    }

    #[test]
    fn credentials_are_extended_by_lines() {
        let mut ctx = MachineCredentialContext::default();
        for (data, expected) in [("a", "a"), ("b\n", "a\nb\n"), ("c", "a\nb\nc")] {
            append_credential(&mut ctx, "x", data).unwrap();
            assert_eq!(
                &*machine_credential_find(&ctx, "x").unwrap().data,
                expected.as_bytes()
            );
        }
        machine_credential_add(&mut ctx, "empty", Vec::new()).unwrap();
        append_credential(&mut ctx, "empty", "a").unwrap();
        assert_eq!(&*machine_credential_find(&ctx, "empty").unwrap().data, b"a");
    }
}
