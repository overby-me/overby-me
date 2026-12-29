//! The first half of `run_virtual_machine()` of vmspawn.c: everything until QEMU can be started. What is written to QEMU's
//! command line and configuration file is in the same order.

use std::os::fd::{AsFd, AsRawFd, OwnedFd};

use nix::fcntl::{AT_FDCWD, OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::architecture::{Architecture, native_architecture};
use sd_basic::capability_util::{CAP_NET_ADMIN, have_effective_cap};
use sd_basic::env_util::getenv;
use sd_basic::escape::octescape_full;
use sd_basic::ether_addr_util::ether_addr_is_null;
use sd_basic::fork_notify::{ForkNotify, fork_journal_remote};
use sd_basic::id128::{Id128, sd_id128_get_invocation_app_specific, sd_id128_randomize};
use sd_basic::initrd_cpio::initrd_cpio_credentials_to_tempfile;
use sd_basic::machine_credential::{machine_credential_add, machine_credential_load};
use sd_basic::namespace_util::userns_acquire_self_root;
use sd_basic::path_util::{find_executable, path_is_safe, path_join, path_startswith};
use sd_basic::rm_rf::RemoveOnDrop;
use sd_basic::socket_util::socketpair;
use sd_basic::stat_util::{is_socket, verify_regular_at};
use sd_basic::string_util::on_off;
use sd_basic::strv::strv_contains;
use sd_basic::terminal_util::{openpt_allocate, term_env_valid};
use sd_basic::tmpfile_util::mkdtemp_open;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno};
use sd_boot_shared::kernel_image::KernelImageType;
use sd_dissect::nsresource::{
    nsresource_add_netif_tap, nsresource_connect, nsresource_register_userns,
};
use sd_machine_shared::machine_util::{DiskType, ImageFormat};
use sd_net_shared::netif_util::{net_generate_mac, net_shorten_ifname};
use sd_shared::log_error_synthetic;

use super::cmdline::{
    OvmfVars, QemuCommand, SmbiosDir, append_credential, cmdline_add_credentials,
    cmdline_add_kernel_cmdline, cmdline_add_ovmf, cmdline_add_smbios11, make_sidecar_path,
};
use super::events::{add_vsock_credential, open_vsock};
use super::helpers::{
    UidMap, generate_ssh_keypair, grow_image, kernel_cmdline_maybe_append_root, merge_initrds,
    start_tpm, start_virtiofsd,
};
use super::options::{Args, StateMode};
use crate::vmspawn_bind_volume::disk_type_from_bind_volume_config;
use crate::vmspawn_qmp::{MachineConfig, NetworkInfo, VMSPAWN_PCIE_HOTPLUG_SPARES, VirtiofsInfo};
use crate::vmspawn_settings::{ConfidentialComputing, ConsoleMode, ConsoleTransport};
use crate::vmspawn_util::{
    ARCHITECTURE_NEEDS_PCIE_ROOT_PORTS, ARCHITECTURE_SUPPORTS_CXL, ARCHITECTURE_SUPPORTS_HPET,
    ARCHITECTURE_SUPPORTS_SMM, ARCHITECTURE_SUPPORTS_TPM, ARCHITECTURE_SUPPORTS_VMGENID,
    NetworkStack, OvmfConfig, QEMU_MACHINE_TYPE, QEMU_SERIAL_CONSOLE_NAME, QemuFdset,
    format_qemu_fdset_path,
};

const VM_TAP_HASH_KEY: Id128 = Id128::from_bytes([
    0x01, 0xd0, 0xc6, 0x4c, 0x2b, 0xdf, 0x24, 0xfb, 0xc0, 0xf8, 0xb2, 0x09, 0x7d, 0x59, 0xb2, 0x93,
]);
const VMGENID_APP_ID: Id128 = Id128::from_bytes([
    0xbd, 0x84, 0x6d, 0xe3, 0xe4, 0x7d, 0x4b, 0x6c, 0xa6, 0x85, 0x4a, 0x87, 0x0f, 0x3c, 0xa3, 0xa0,
]);

/// Where the Quote Generation Service of the host is, which a guest under TDX needs. That of Intel is a socket in the file
/// system, others use AF_VSOCK.
const TDX_QGS_UNIX_SOCKET_PATH: &str = "/run/tdx-qgs/qgs.socket";
const TDX_QGS_VSOCK_CID: &str = "2";
const TDX_QGS_VSOCK_PORT: &str = "4050";

/// The device numbers for PCIe root ports. Lower ones are given out by QEMU, and 0x1f is the LPC bridge.
const VMSPAWN_PCIE_PACK_BASE_SLOT: usize = 0x10;
const VMSPAWN_PCIE_PACK_END_SLOT: usize = 0x1f;
const VMSPAWN_PCIE_PACK_MAX_PORTS: usize =
    (VMSPAWN_PCIE_PACK_END_SLOT - VMSPAWN_PCIE_PACK_BASE_SLOT) * 8;

const SSHD_DROPIN: &str = "[Service]\n\
    ExecStartPre=systemd-tmpfiles --create --inline 'f^ /run/sshd-vsock-%i/authorized_keys 0444 root root - \
    ssh.ephemeral-authorized_keys-all'\n\
    ExecStart=\n\
    ExecStart=-sshd -i -o 'AuthorizedKeysFile=/run/sshd-vsock-%i/authorized_keys .ssh/authorized_keys'\n\
    ImportCredential=ssh.ephemeral-authorized_keys-all\n\
    RuntimeDirectory=sshd-vsock-%i\n";

/// What is kept for as long as QEMU runs. The fields are in the order in which it is given up, helpers before the directory
/// where their sockets are.
#[derive(Default)]
pub struct Resources {
    merged_initrd: Option<RemoveOnDrop>,
    credentials_cpio: Option<RemoveOnDrop>,
    smbios_dir: Option<RemoveOnDrop>,
    pub ovmf_vars: Option<OvmfVars>,
    /// Our side of the terminal of the machine, or of QEMU.
    pub master: Option<OwnedFd>,
    /// Our end of the connection to QEMU, and the one that it gets.
    pub bridge_fds: Option<(OwnedFd, OwnedFd)>,
    pub helpers: Vec<ForkNotify>,
    pub notify_socket: Option<OwnedFd>,
    pub ssh_private_key_path: Option<String>,
}

type Keys<'a> = &'a [(&'a str, &'a str)];

pub struct Prepare<'a> {
    pub args: &'a mut Args,
    pub cmd: &'a mut QemuCommand,
    pub config: &'a mut MachineConfig,
    pub resources: &'a mut Resources,
    pub runtime_dir: &'a str,
}

/// In units of 1M, as QEMU wants it.
fn mebibytes(size: u64) -> String {
    format!("{}M", size.div_ceil(1 << 20))
}

impl Prepare<'_> {
    fn coco(&self) -> ConfidentialComputing {
        self.args.confidential_computing
    }

    fn machine_name(&self) -> &str {
        self.args.machine.as_deref().unwrap_or_default()
    }

    fn uses_virtiofs(&self) -> bool {
        self.args.directory.is_some() || !self.args.runtime_mounts.is_empty()
    }

    /// The computer without its devices.
    pub fn machine(&mut self, ovmf_config: Option<&OvmfConfig>) -> Result {
        let coco = self.coco();
        let virtiofs = self.uses_virtiofs();
        let cmd = &mut *self.cmd;
        cmd.section("machine", None, &[("type", QEMU_MACHINE_TYPE)])?;
        if coco != ConfidentialComputing::No {
            cmd.key("kernel-irqchip", "split")?;
        }
        if let Some(ovmf_config) = ovmf_config
            && ARCHITECTURE_SUPPORTS_SMM
            && coco == ConfidentialComputing::No
        {
            cmd.key("smm", on_off(ovmf_config.has_feature("requires-smm")))?;
        }
        if ARCHITECTURE_SUPPORTS_CXL && coco == ConfidentialComputing::No {
            cmd.key("cxl", "on")?;
        }
        if virtiofs {
            cmd.key("memory-backend", "mem")?;
        }
        if ARCHITECTURE_SUPPORTS_HPET {
            cmd.key("hpet", "off")?;
        }
        match coco {
            ConfidentialComputing::SevSnp => cmd.key("confidential-guest-support", "snp0")?,
            ConfidentialComputing::Tdx => cmd.key("confidential-guest-support", "tdx0")?,
            ConfidentialComputing::No => {}
        }

        let cpus = self.args.cpus.as_deref().unwrap_or("1");
        cmd.section("smp-opts", None, &[("cpus", cpus)])?;
        cmd.section("memory", None, &[("size", &mebibytes(self.args.ram))])?;
        if self.args.ram_max > 0 {
            cmd.key("maxmem", &mebibytes(self.args.ram_max))?;
            cmd.key("slots", &self.args.ram_slots.max(1).to_string())?;
        }
        cmd.section(
            "object",
            Some("rng0"),
            &[("qom-type", "rng-random"), ("filename", "/dev/urandom")],
        )?;
        cmd.section(
            "device",
            Some("rng-device0"),
            &[("driver", "virtio-rng-pci"), ("rng", "rng0")],
        )?;
        if coco == ConfidentialComputing::No {
            cmd.section(
                "device",
                Some("balloon0"),
                &[("driver", "virtio-balloon"), ("free-page-reporting", "on")],
            )?;
        }

        if ARCHITECTURE_SUPPORTS_VMGENID {
            let vmgenid =
                sd_id128_get_invocation_app_specific(VMGENID_APP_ID).unwrap_or_else(|e| {
                    log_debug_errno!(
                        e,
                        "Failed to get invocation ID, making up randomized vmgenid"
                    );
                    sd_id128_randomize()
                });
            cmd.section("device", Some("vmgenid0"), &[("driver", "vmgenid")])?;
            cmd.key("guid", &vmgenid.to_uuid_string())?;
        }
        Ok(())
    }

    /// QEMU does not run the machine yet (`-S`). It gets the devices from us first.
    pub fn cmdline(&mut self, qemu_binary: &str) {
        self.cmd.args([qemu_binary, "-S", "-no-user-config"]);
        if !self.args.uuid.is_null() {
            self.cmd.args(["-uuid", &self.args.uuid.to_uuid_string()]);
        }
    }

    pub fn network(&mut self) -> Result {
        let network = match self.args.network_stack {
            NetworkStack::None => {
                self.cmd.args(["-nic", "none"]);
                return Ok(());
            }
            NetworkStack::User => NetworkInfo::User,
            NetworkStack::Tap if have_effective_cap(CAP_NET_ADMIN) != Ok(true) => {
                let userns_fd = userns_acquire_self_root()
                    .map_err(|e| log_error_errno!(e, "Failed to acquire userns"))?;
                let name = format!("vmspawn-{}-{}", std::process::id(), self.machine_name());
                let mut link = nsresource_connect()
                    .map_err(|e| log_error_errno!(e, "Failed to connect to nsresourced"))?;
                nsresource_register_userns(Some(&mut link), Some(&name), Some(userns_fd.as_fd()))
                    .map_err(|e| {
                    log_error_errno!(
                        e,
                        "Failed to register user namespace with systemd-nsresourced"
                    )
                })?;
                let (fd, _) = nsresource_add_netif_tap(Some(&mut link), Some(userns_fd.as_fd()))
                    .map_err(|e| log_error_errno!(e, "Failed to allocate network tap device"))?;
                NetworkInfo::TapByFd(fd)
            }
            NetworkStack::Tap => {
                let ifname = format!("vt-{}", self.machine_name());
                let mac = if ether_addr_is_null(&self.args.network_provided_mac) {
                    net_generate_mac(self.machine_name(), VM_TAP_HASH_KEY, 0).map_err(|e| {
                        log_error_errno!(
                            e,
                            "Failed to generate predictable MAC address for VM side"
                        )
                    })?
                } else {
                    self.args.network_provided_mac
                };
                NetworkInfo::TapByName {
                    ifname: net_shorten_ifname(&ifname, false).unwrap_or(ifname),
                    mac,
                }
            }
        };
        self.config.network = Some(network);
        Ok(())
    }

    /// Memory that virtiofsd can map as well. It may take more than the usual kind, so only if there is a need.
    pub fn shared_memory(&mut self) -> Result {
        if !self.uses_virtiofs() {
            return Ok(());
        }
        self.cmd.section(
            "object",
            Some("mem"),
            &[
                ("qom-type", "memory-backend-memfd"),
                ("size", &mebibytes(self.args.ram)),
                ("share", "on"),
            ],
        )
    }

    pub fn accel(&mut self, use_kvm: bool, kvm_device_fd: Option<&OwnedFd>) -> Result {
        let accel = ("accel", if use_kvm { "kvm" } else { "tcg" });
        let Some(fd) = kvm_device_fd else {
            return self.cmd.section("accel", None, &[accel]);
        };
        self.cmd
            .cmdline_add_fdset(QemuFdset::Kvm, fd.as_raw_fd(), "/dev/kvm");
        let device = format_qemu_fdset_path(QemuFdset::Kvm);
        self.cmd
            .section("accel", None, &[accel, ("device", &device)])
    }

    pub fn confidential_computing(&mut self) -> Result {
        let coco = self.coco();
        let cmd = &mut *self.cmd;
        match coco {
            ConfidentialComputing::No => Ok(()),
            // Encrypted pages are marked with bit 51 of the address on all processors that have it. The hashes make kernel,
            // initrd and command line a part of what is measured.
            ConfidentialComputing::SevSnp => cmd.section(
                "object",
                Some("snp0"),
                &[
                    ("qom-type", "sev-snp-guest"),
                    ("cbitpos", "51"),
                    ("reduced-phys-bits", "1"),
                    ("kernel-hashes", "on"),
                ],
            ),
            // QEMU only connects to that service when the guest wants a quote, so nothing is lost if there is none.
            ConfidentialComputing::Tdx => {
                cmd.section("object", Some("tdx0"), &[("qom-type", "tdx-guest")])?;
                let found = is_socket(TDX_QGS_UNIX_SOCKET_PATH).unwrap_or_else(|e| {
                    log_debug_errno!(
                        e,
                        "Failed to check for QGS socket '{TDX_QGS_UNIX_SOCKET_PATH}', falling back to vsock"
                    );
                    false
                });
                if found {
                    cmd.key("quote-generation-socket.type", "unix")?;
                    cmd.key("quote-generation-socket.path", TDX_QGS_UNIX_SOCKET_PATH)?;
                    log_debug!(
                        "Using TDX Quote Generation Service at unix socket {TDX_QGS_UNIX_SOCKET_PATH}."
                    );
                } else {
                    cmd.key("quote-generation-socket.type", "vsock")?;
                    cmd.key("quote-generation-socket.cid", TDX_QGS_VSOCK_CID)?;
                    cmd.key("quote-generation-socket.port", TDX_QGS_VSOCK_PORT)?;
                    log_debug!(
                        "No QGS unix socket found, pointing TDX quote generation at vsock \
                         {TDX_QGS_VSOCK_CID}:{TDX_QGS_VSOCK_PORT}."
                    );
                }
                Ok(())
            }
        }
    }

    /// For SNP a model with a name, so that what is measured does not depend on the host. This one is the oldest that has it.
    pub fn cpu(&mut self) {
        let model = match self.coco() {
            _ if !cfg!(target_arch = "x86_64") => "max",
            ConfidentialComputing::SevSnp => "EPYC-v4",
            ConfidentialComputing::Tdx => "host",
            ConfidentialComputing::No => "max,hv_relaxed,hv-vapic,hv-time",
        };
        self.cmd.args(["-cpu", model]);
    }

    pub fn console(&mut self) -> Result {
        let mode = self.args.console_mode;
        match mode {
            // Native as well: on our own standard input and output QEMU would set O_NONBLOCK.
            ConsoleMode::Native | ConsoleMode::ReadOnly | ConsoleMode::Interactive => {
                let (master, pty_path) = openpt_allocate(OFlag::O_RDWR | OFlag::O_NONBLOCK)
                    .map_err(|e| log_error_errno!(e, "Failed to setup pty"))?;
                self.resources.master = Some(master);
                self.cmd.args(["-nographic", "-nodefaults"]);

                // With "mux" there is the monitor of QEMU on Ctrl-a c.
                let native = mode == ConsoleMode::Native;
                self.cmd.section(
                    "chardev",
                    Some("console"),
                    &[
                        ("backend", "serial"),
                        ("path", &pty_path),
                        ("mux", on_off(native)),
                    ],
                )?;
                if native {
                    self.cmd
                        .section("mon", Some("mon0"), &[("chardev", "console")])?;
                }
            }
            ConsoleMode::Gui => return self.console_gui(),
            ConsoleMode::Headless => {
                self.cmd.args(["-nographic", "-nodefaults"]);
                return Ok(());
            }
        }

        // With -serial it goes to the default of the platform, some of which cannot be named in the configuration file.
        if self.args.console_transport == ConsoleTransport::Serial {
            self.cmd.args(["-serial", "chardev:console"]);
            return Ok(());
        }
        self.cmd.section(
            "device",
            Some("vmspawn-virtio-serial-pci"),
            &[("driver", "virtio-serial-pci")],
        )?;
        self.cmd.section(
            "device",
            Some("virtconsole0"),
            &[("driver", "virtconsole"), ("chardev", "console")],
        )
    }

    fn console_gui(&mut self) -> Result {
        self.cmd.args(["-vga", "virtio"]);
        // For the clipboard, and a keyboard at USB, since for one of these the firmware knows its layout, and tells the boot
        // loader.
        let devices: [(&str, &str, Keys<'_>); 5] = [
            ("device", "virtio-serial0", &[("driver", "virtio-serial")]),
            (
                "chardev",
                "vdagent",
                &[
                    ("backend", "qemu-vdagent"),
                    ("clipboard", "on"),
                    ("debug", "0"),
                ],
            ),
            (
                "device",
                "vdagent-port0",
                &[
                    ("driver", "virtserialport"),
                    ("chardev", "vdagent"),
                    ("name", "org.qemu.guest_agent.0"),
                ],
            ),
            ("device", "xhci0", &[("driver", "qemu-xhci")]),
            (
                "device",
                "usb-kbd0",
                &[("driver", "usb-kbd"), ("bus", "xhci0.0")],
            ),
        ];
        for (section_type, id, keys) in devices {
            self.cmd.section(section_type, Some(id), keys)?;
        }
        // The window is gone as soon as the machine is, with anything that would say why.
        self.args
            .kernel_cmdline_extra
            .insert(0, "systemd.minimum_uptime_sec=15".to_owned());
        Ok(())
    }

    /// Firmware that is mapped into memory is loaded with -bios, and under confidential computing any.
    pub fn firmware(&mut self, ovmf_config: Option<&OvmfConfig>) -> Result {
        let Some(ovmf_config) = ovmf_config else {
            return Ok(());
        };
        if self.coco() != ConfidentialComputing::No
            || ovmf_config.device.as_deref() == Some("memory")
        {
            self.cmd.args(["-bios", &ovmf_config.path]);
            return Ok(());
        }
        self.resources.ovmf_vars = cmdline_add_ovmf(self.args, self.cmd, ovmf_config)?;
        Ok(())
    }

    pub fn kernel(&mut self) -> Result {
        let Some(linux) = &self.args.linux else {
            return Ok(());
        };
        self.cmd.args(["-kernel", linux]);
        if self.args.linux_image_type != Some(KernelImageType::Uki)
            && let Some(image) = self.args.image.clone()
        {
            kernel_cmdline_maybe_append_root(self.args, &image)?;
        }
        Ok(())
    }

    pub fn image(&mut self) -> Result {
        let Some(image) = &self.args.image else {
            return Ok(());
        };
        // Upstream has an assertion there, which anybody can trigger.
        if self.args.directory.is_some() {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "--directory= and --image= may not be combined."
            ));
        }
        if self.args.image_format == ImageFormat::Qcow2 {
            verify_regular_at(AT_FDCWD, image, true).map_err(|e| {
                log_error_errno!(
                    e,
                    "Block device '{image}' cannot be used with 'qcow2' format, only 'raw' is supported"
                )
            })?;
        }
        if self.args.image_disk_type == DiskType::VirtioScsiCdrom {
            if strv_contains(&self.args.kernel_cmdline_extra, "rw") {
                self.args.kernel_cmdline_extra.push("ro".to_owned());
            }
            return Ok(());
        }
        // Otherwise the overlay gets that size.
        if !self.args.ephemeral {
            grow_image(image, self.args.grow_image, self.args.quiet)?;
        }
        Ok(())
    }

    fn virtiofs(&mut self, directory: &str, map: UidMap, id: &str, tag: &str) -> Result {
        let (socket_path, child) = start_virtiofsd(directory, map, self.runtime_dir)?;
        self.resources.helpers.push(child);
        self.config.virtiofs.push(VirtiofsInfo {
            id: id.to_owned(),
            socket_path,
            tag: tag.to_owned(),
            pcie_port: None,
        });
        Ok(())
    }

    pub fn directory(&mut self, directory: &str) -> Result {
        let map = UidMap {
            source: self.args.uid_shift,
            target: 0,
            range: self.args.uid_range,
        };
        self.virtiofs(directory, map, "rootdir", "root")?;
        self.args
            .kernel_cmdline_extra
            .push("root=root rootfstype=virtiofs rw".to_owned());
        Ok(())
    }

    /// The guest is told where its console is, and what terminal it has to do with, since not all of them can be asked.
    pub fn console_cmdline(&mut self) {
        if matches!(
            self.args.console_mode,
            ConsoleMode::Gui | ConsoleMode::Headless
        ) {
            return;
        }
        let console = match self.args.console_transport {
            ConsoleTransport::Serial => QEMU_SERIAL_CONSOLE_NAME,
            ConsoleTransport::Virtio => "hvc0",
        };
        let extra = &mut self.args.kernel_cmdline_extra;
        extra.insert(0, format!("console={console}"));
        let term = getenv("TERM");
        if term_env_valid(term.as_deref())
            && let Some(term) = term
        {
            for tty_key in ["systemd.tty.term.hvc0", "TERM"] {
                extra.insert(0, format!("{tty_key}={term}"));
            }
        }
    }

    pub fn runtime_mounts(&mut self) -> Result {
        let (mut fstab_extra, mut fstab_extra_initrd) = (String::new(), String::new());
        for (j, m) in std::mem::take(&mut self.args.runtime_mounts)
            .iter()
            .enumerate()
        {
            let id = format!("mnt{j}");
            let map = UidMap {
                source: m.source_uid,
                target: m.target_uid,
                range: 1,
            };
            self.virtiofs(&m.source, map, &id, &id)?;

            // The initrd's /run is moved over that of the root file system, so whatever the initrd has mounted there is out of
            // sight. What belongs below /run is mounted in the initrd's own. A path with ".." may lead elsewhere.
            let below_run = path_is_safe(&m.target)
                && path_startswith(&m.target, "/run").is_some_and(|p| !p.is_empty());
            let target = octescape_full(&m.target, " \t");
            let mode = if m.read_only { "ro" } else { "rw" };
            if below_run {
                fstab_extra_initrd += &format!("{id} {target} virtiofs {mode}\n");
            }
            let initrd = if below_run { "" } else { ",x-initrd.mount" };
            fstab_extra += &format!("{id} {target} virtiofs {mode}{initrd}\n");
        }
        for (id, lines) in [
            ("fstab.extra", fstab_extra),
            ("fstab.extra.initrd", fstab_extra_initrd),
        ] {
            if !lines.is_empty() {
                append_credential(&mut self.args.credentials, id, &lines)?;
            }
        }
        Ok(())
    }

    pub fn smbios_dir(&mut self) -> Result<SmbiosDir> {
        let (fd, path) = mkdtemp_open(Some("/var/tmp/vmspawn-smbios-XXXXXX"), OFlag::empty())
            .map_err(|e| log_error_errno!(e, "Failed to create temporary directory"))?;
        self.resources.smbios_dir = Some(RemoveOnDrop(Some(path.clone())));
        let smbios = SmbiosDir { fd, path };
        cmdline_add_smbios11(self.args, self.cmd, &smbios)?;
        Ok(smbios)
    }

    /// The path of swtpm, if there is to be a TPM. If nobody has asked for one it may as well be missing.
    fn find_swtpm(&mut self) -> Result<Option<String>> {
        if !ARCHITECTURE_SUPPORTS_TPM {
            let architecture = native_architecture().as_str();
            match self.args.tpm {
                Some(true) => {
                    return Err(log_error_synthetic!(
                        Errno::EOPNOTSUPP,
                        "TPM not supported on {architecture}, refusing"
                    ));
                }
                Some(false) => {}
                None => {
                    self.args.tpm = Some(false);
                    log_debug!(
                        "TPM not supported on {architecture}, disabling tpm autodetection and continuing"
                    );
                }
            }
        }
        if self.args.tpm == Some(false) {
            return Ok(None);
        }
        if self.args.tpm_state_mode == StateMode::Auto && !self.args.ephemeral {
            let path = make_sidecar_path(self.args, ".tpmstate")?;
            log_debug!("Storing TPM state persistently under '{path}'.");
            self.args.tpm_state_path = Some(path);
        }
        match find_executable("swtpm") {
            Ok(swtpm) => Ok(Some(swtpm)),
            Err(e) if self.args.tpm == Some(true) => {
                Err(log_error_errno!(e, "Failed to find swtpm binary"))
            }
            Err(Errno::ENOENT) => Ok(None),
            Err(e) => Err(log_error_errno!(e, "Error detecting swtpm")),
        }
    }

    pub fn tpm(&mut self, sd_socket_activate: &str) -> Result {
        let Some(swtpm) = self.find_swtpm()? else {
            return Ok(());
        };
        let path = match start_tpm(self.args, &swtpm, self.runtime_dir, sd_socket_activate) {
            Ok((path, child)) => {
                self.resources.helpers.push(child);
                path
            }
            Err(e) if self.args.tpm == Some(true) => {
                return Err(log_error_errno!(e, "Failed to start tpm"));
            }
            Err(e) => {
                log_debug_errno!(e, "Failed to start tpm, ignoring");
                return Ok(());
            }
        };

        self.cmd.section(
            "chardev",
            Some("chrtpm"),
            &[("backend", "socket"), ("path", &path)],
        )?;
        self.cmd.section(
            "tpmdev",
            Some("tpm0"),
            &[("type", "emulator"), ("chardev", "chrtpm")],
        )?;
        let driver = match native_architecture() {
            Architecture::X86_64 => "tpm-tis",
            Architecture::Arm64 | Architecture::Arm64Be => "tpm-tis-device",
            _ => return Ok(()),
        };
        self.cmd.section(
            "device",
            Some("tpmdev0"),
            &[("driver", driver), ("tpmdev", "tpm0")],
        )
    }

    /// Receives the journal of the guest in a file or directory of the host.
    pub fn forward_journal(&mut self, child_cid: u32) -> Result {
        let Some(forward_journal) = &self.args.forward_journal else {
            return Ok(());
        };
        let listen_address = format!("vsock:{}:{child_cid}", libc::VMADDR_CID_HOST);
        let child = fork_journal_remote(
            &listen_address,
            forward_journal,
            &self.args.forward_journal_limits,
        )?;
        self.resources.helpers.push(child);
        machine_credential_add(
            &mut self.args.credentials,
            "journal.forward_to_socket",
            listen_address.into(),
        )
    }

    pub fn ssh_key(&mut self) -> Result {
        if !self.args.pass_ssh_key {
            return Ok(());
        }
        let key_type = self.args.ssh_key_type.as_deref().unwrap_or("ed25519");
        let private_key_path = path_join(&[self.runtime_dir, key_type]);
        generate_ssh_keypair(&private_key_path, key_type)?;

        let credentials = &mut self.args.credentials;
        let cred_path = format!("ssh.ephemeral-authorized_keys-all:{private_key_path}.pub");
        machine_credential_load(credentials, &cred_path)
            .map_err(|e| log_error_errno!(e, "Failed to load credential {cred_path}"))?;

        // For distributions with an sshd@.service of their own. sshd reads the keys as the user who logs in, and credentials
        // are only for root, so there has to be a copy.
        let id = "systemd.unit-dropin.sshd-vsock@.service";
        machine_credential_add(credentials, id, SSHD_DROPIN.into())
            .map_err(|e| log_error_errno!(e, "Failed to set credential {id}"))?;
        self.resources.ssh_private_key_path = Some(private_key_path);
        Ok(())
    }

    pub fn notify_socket(&mut self) -> Result {
        let fd = open_vsock().map_err(|e| log_error_errno!(e, "Failed to open VSOCK"))?;
        add_vsock_credential(&mut self.args.credentials, fd.as_fd())
            .map_err(|e| log_error_errno!(e, "Failed to add VSOCK credential"))?;
        self.resources.notify_socket = Some(fd);
        Ok(())
    }

    /// Initrds and credentials, so everything that adds one of these has to come before.
    ///
    /// A guest under confidential computing does not trust the SMBIOS tables unless its boot loader has measured them. There
    /// the credentials are in an initrd, which is measured, too. That takes a recent systemd in the guest, so others get them
    /// in the SMBIOS tables.
    pub fn initrd_and_credentials(&mut self, smbios: &SmbiosDir) -> Result {
        let direct_boot =
            self.args.linux.is_some() && self.args.linux_image_type != Some(KernelImageType::Uki);
        let use_initrd_cpio = !self.args.credentials.credentials.is_empty()
            && match self.coco() {
                ConfidentialComputing::SevSnp => true,
                ConfidentialComputing::Tdx => direct_boot,
                ConfidentialComputing::No => false,
            };
        if use_initrd_cpio {
            let path = initrd_cpio_credentials_to_tempfile(&self.args.credentials)?;
            self.args.initrds.extend(path.clone());
            self.resources.credentials_cpio = Some(RemoveOnDrop(path));
        }

        match self.args.initrds.as_slice() {
            [] => {}
            [initrd] => self.cmd.args(["-initrd", initrd]),
            initrds => {
                let merged = merge_initrds(initrds)?;
                if let Some(path) = &merged.0 {
                    self.cmd.args(["-initrd", path]);
                }
                self.resources.merged_initrd = Some(merged);
            }
        }
        if !use_initrd_cpio {
            cmdline_add_credentials(self.args, self.cmd, smbios)?;
        }
        cmdline_add_kernel_cmdline(self.args, self.cmd, smbios)
    }

    /// The connection by which we control QEMU.
    pub fn qemu_config_add_qmp_monitor(&mut self) -> Result {
        let (ours, qemus) = socketpair(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0)
            .map_err(|e| log_error_errno!(e, "Failed to create QMP socketpair"))?;
        let fd = qemus.as_raw_fd();
        self.cmd.section(
            "chardev",
            Some("qmp"),
            &[("backend", "socket"), ("fd", &fd.to_string())],
        )?;
        self.cmd.pass_fds.push(fd);
        self.cmd.section(
            "mon",
            Some("qmp"),
            &[("chardev", "qmp"), ("mode", "control")],
        )?;
        self.resources.bridge_fds = Some((ours, qemus));
        Ok(())
    }

    /// The bus of the computer itself does not take devices while the machine is there, and that is when we add them. So there
    /// is a port for each that we know of, and some more.
    pub fn pcie_root_ports(&mut self) -> Result {
        if !ARCHITECTURE_NEEDS_PCIE_ROOT_PORTS {
            return Ok(());
        }
        let args = &*self.args;
        // Without an image one port stays free, as with upstream.
        let extra_drives = args.extra_drives.iter().map(|d| d.disk_type);
        let bind_volumes = args
            .bind_volumes
            .iter()
            .filter_map(|bv| disk_type_from_bind_volume_config(bv.config.as_deref()));
        let n_drive_ports = std::iter::once(args.image_disk_type)
            .chain(extra_drives.map(|t| t.unwrap_or(args.image_disk_type)))
            .chain(bind_volumes)
            .filter(|t| !matches!(t, DiskType::VirtioScsi | DiskType::VirtioScsiCdrom))
            .count();
        let n_builtin_ports = n_drive_ports
            + usize::from(self.config.network.is_some())
            + self.config.virtiofs.len()
            + usize::from(self.config.vsock.is_some());
        let n_pcie_ports = n_builtin_ports + VMSPAWN_PCIE_HOTPLUG_SPARES;
        if n_pcie_ports > VMSPAWN_PCIE_PACK_MAX_PORTS {
            return Err(log_error_synthetic!(
                Errno::E2BIG,
                "Too many PCIe root ports requested ({n_pcie_ports}, max {VMSPAWN_PCIE_PACK_MAX_PORTS}). Reduce the \
                 number of extra drives or runtime mounts."
            ));
        }

        for i in 0..n_pcie_ports {
            let id = match i.checked_sub(n_builtin_ports) {
                None => format!("vmspawn-pcieport-{i}"),
                Some(spare) => format!("vmspawn-hotplug-pci-root-port-{spare}"),
            };
            let number = (i + 1).to_string();
            self.cmd
                .section("device", Some(&id), &[("driver", "pcie-root-port")])?;
            self.cmd.key("chassis", &number)?;
            self.cmd.key("slot", &number)?;

            // Eight of them make one device of several functions, and devices can still be added to each.
            let (slot, function) = (VMSPAWN_PCIE_PACK_BASE_SLOT + i / 8, i % 8);
            self.cmd.key("addr", &format!("{slot:#x}.{function}"))?;
            if function == 0 {
                self.cmd.key("multifunction", "on")?;
            }
        }
        Ok(())
    }
}

/// `/dev/vhost-vsock`, unless we were given it.
pub fn open_vhost_vsock(vhost_device_fd: Option<OwnedFd>) -> Result<OwnedFd> {
    if let Some(fd) = vhost_device_fd {
        return Ok(fd);
    }
    let flags = OFlag::O_RDWR | OFlag::O_CLOEXEC;
    open("/dev/vhost-vsock", flags, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open /dev/vhost-vsock as read/write"))
}
