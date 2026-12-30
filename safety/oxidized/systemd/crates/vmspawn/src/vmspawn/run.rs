//! `run_virtual_machine()` of vmspawn.c: starts QEMU, gives it the devices, and looks after it until it is gone.

use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::rc::Rc;

use nix::fcntl::{AT_FDCWD, OFlag};
use nix::unistd::read;
use sd_basic::ansi_color::terminal_is_dumb;
use sd_basic::cgroup_util::{cg_pid_get_unit, cg_pid_get_user_unit};
use sd_basic::env_util::{secure_getenv, set_unset_env};
use sd_basic::errno::errno_of;
use sd_basic::escape::{ShellEscapeFlags, quote_command_line};
use sd_basic::exec_util::execv;
use sd_basic::extract_word::ExtractFlags;
use sd_basic::glyph_util::Glyph;
use sd_basic::id128::Id128;
use sd_basic::io_util::loop_write;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, log_enabled};
use sd_basic::osc_context::{osc_context_close, osc_context_open_vm, osc_context_print};
use sd_basic::path_lookup::runtime_directory_make;
use sd_basic::path_util::find_executable;
use sd_basic::pidref::{KillOnDrop, PidRef, pidref_set_pid};
use sd_basic::polkit_agent::{polkit_agent_close, polkit_agent_open};
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork_full};
use sd_basic::rm_rf::{RemoveFlags, RemoveOnDrop, rm_rf};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::sd_daemon::sd_notify;
use sd_basic::strv::strv_split_and_extend_full;
use sd_basic::terminal_util::pty_open_peer;
use sd_basic::tmpfile_util::fopen_temporary_child_at;
use sd_basic::unit_name::{UnitNameMangle, unit_name_mangle_with_suffix};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full_errno_field, log_info,
    log_warning, log_warning_errno,
};
use sd_bus::Bus;
use sd_daemon_shared::bus_event::{bus_attach_event, bus_match_signal_async_floating};
use sd_daemon_shared::event_source::{add_child, add_memory_pressure, add_signal, add_sigrtmin18};
use sd_daemon_shared::{Daemon, application, daemon::event_loop};
use sd_machine_shared::discover_image::ImagePathLock;
use sd_machine_shared::machine_bind_user::machine_bind_user_prepare;
use sd_machine_shared::machine_register::{
    MachineRegistration, MachineRegistrationContext, register_machine_with_fallback_and_log,
    unregister_machine_with_fallback_and_log,
};
use sd_machine_shared::snapshot_util::create_ephemeral_snapshot;
use sd_shared::log_error_synthetic;
use sd_shared::pretty_print::terminal_tint_color;
use sd_shared::ptyfwd::{
    HasPtyForward, PtyForward, PtyForwardFlags, pty_forward_new, pty_forward_on_exit,
};
use sd_varlink::json::Value;

use super::cmdline::{QemuCommand, prepare_device_info};
use super::events::{SshInfo, on_child_exit, setup_notify_parent, shutdown_vm_graceful};
use super::helpers::bind_user_setup;
use super::options::Args;
use super::prepare::{Prepare, Resources, open_vhost_vsock};
use crate::vmspawn_qmp::{
    MachineConfig, VmspawnQmpBridge, VsockInfo, vmspawn_qmp_init, vmspawn_qmp_probe_features,
    vmspawn_qmp_setup_drives, vmspawn_qmp_setup_network, vmspawn_qmp_setup_virtiofs,
    vmspawn_qmp_setup_vsock, vmspawn_qmp_start,
};
use crate::vmspawn_scope::{ScopeParameters, allocate_scope, terminate_scope};
use crate::vmspawn_settings::{ConfidentialComputing, ConsoleMode, Firmware};
use crate::vmspawn_util::{
    FindOvmfConfigFlags, OvmfConfig, find_ovmf_config, find_qemu_binary, load_ovmf_config,
    qemu_check_kvm_support, qemu_check_vsock_support, vsock_fix_child_cid,
};
use crate::vmspawn_varlink::{
    Subscriber, vmspawn_varlink_context_free, vmspawn_varlink_quit, vmspawn_varlink_setup,
};

type AttachedServer = sd_daemon_shared::AttachedServer<VirtualMachine>;

/// The state of the event loop, from when QEMU is there.
pub struct VirtualMachine {
    // The forwarder goes first, so that it restores the terminal.
    forward: Option<PtyForward>,
    pub daemon: Daemon<Self>,
    pub bridge: VmspawnQmpBridge,
    pub varlink_server: Option<AttachedServer>,
    pub subscribed: Vec<Subscriber>,
    /// QEMU
    pub pid: PidRef,
    /// It got a signal that it cannot ignore.
    pub killed: bool,
    /// `None` if the guest cannot be reached, or could not.
    pub ssh_info: Option<SshInfo>,
    /// What the guest says about how it ended.
    pub exit_status: Option<u8>,
}

application!(VirtualMachine, daemon);

impl HasPtyForward for VirtualMachine {
    fn pty_forward(&mut self) -> &mut Option<PtyForward> {
        &mut self.forward
    }

    fn pty_forward_hangup(&mut self, r: Result) -> Result {
        self.daemon.exit(if r.is_err() {
            libc::EXIT_FAILURE
        } else {
            libc::EXIT_SUCCESS
        });
        Ok(())
    }
}

/// Whoever still waits for a reply of QEMU is told that there will be none.
impl Drop for VirtualMachine {
    fn drop(&mut self) {
        vmspawn_varlink_context_free(self);
        let qmp = self.bridge.qmp.clone();
        qmp.close(self);
    }
}

/// QEMU writes to the terminal of the machine, which nobody reads until that is set up. If it does not come to that, we show
/// what QEMU had to say.
struct EarlyConsole<'a>(Option<BorrowedFd<'a>>);

impl Drop for EarlyConsole<'_> {
    fn drop(&mut self) {
        let Some(master) = self.0 else {
            return;
        };
        let mut buf = [0; 4096];
        loop {
            match read(master, &mut buf) {
                Ok(0) => return,
                Ok(n) => {
                    let _ = loop_write(std::io::stderr().as_fd(), &buf[..n]);
                }
                // It does not block, and EIO means that QEMU is gone.
                Err(Errno::EAGAIN | Errno::EIO) => return,
                Err(e) => {
                    log_debug_errno!(e, "Failed to read QEMU console output, ignoring");
                    return;
                }
            }
        }
    }
}

struct OscContext(Id128);

impl Drop for OscContext {
    fn drop(&mut self) {
        if let Some(seq) = osc_context_close(self.0) {
            osc_context_print(&seq);
        }
    }
}

/// What the machine writes to instead of the directory itself.
struct Snapshot {
    path: String,
    _lock: ImagePathLock,
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        use RemoveFlags as F;
        let flags = F::ROOT | F::PHYSICAL | F::SUBVOLUME | F::MISSING_OK | F::CHMOD;
        let _ = rm_rf(&self.path, flags);
    }
}

/// The connections to the system bus and to the one where our scope is, as far as they are needed. Registration is always
/// tried on the system bus.
fn connect_buses(args: &Args) -> Result<(Option<Bus>, Option<Bus>)> {
    let system = args.runtime_scope == RuntimeScope::System;
    let register = args.register != Some(false);

    let mut system_bus = None;
    if register || system {
        let bus =
            Bus::open_system().map_err(|e| log_error_errno!(e, "Failed to open system bus"))?;
        bus.set_allow_interactive_authorization(args.ask_password);
        system_bus = Some(bus);
    }
    let runtime_bus = if !register && args.keep_unit {
        None
    } else if system {
        system_bus.clone()
    } else {
        Some(Bus::open_user().map_err(|e| log_error_errno!(e, "Failed to open user bus"))?)
    };
    Ok((system_bus, runtime_bus))
}

/// What firmware has to declare for it, in the words of QEMU's descriptions.
fn coco_firmware_feature(coco: ConfidentialComputing) -> Option<&'static str> {
    match coco {
        ConfidentialComputing::No => None,
        ConfidentialComputing::SevSnp => Some("amd-sev-snp"),
        ConfidentialComputing::Tdx => Some("intel-tdx"),
    }
}

pub fn discover_ovmf_config(args: &mut Args) -> Result<(OvmfConfig, Value)> {
    let coco = args.confidential_computing;
    let coco_feature = coco_firmware_feature(coco);
    let include = &mut args.firmware_features_include;
    let mut flags = FindOvmfConfigFlags::empty();
    if let Some(feature) = coco_feature {
        include.insert(feature.to_owned());
        // It cannot store keys, so it has to have them already.
        if include.contains("secure-boot") {
            include.insert("enrolled-keys".to_owned());
        }
        flags = FindOvmfConfigFlags::STATELESS | FindOvmfConfigFlags::REQUIRE_RAW;
    }

    find_ovmf_config(include, &args.firmware_features_exclude, flags).map_err(|e| {
        match (e, coco_feature) {
            (Errno::ENOENT, Some(feature)) => log_full_errno_field!(
                LOG_ERR,
                e,
                "No suitable firmware descriptor found for --coco={coco} (requires stateless firmware in raw format with \
                 the '{feature}' firmware feature). Install a suitable firmware, select a firmware descriptor with \
                 --firmware=, or opt in with --secure-boot=yes if the installed firmware enforces Secure Boot."
            ),
            _ => log_error_errno!(e, "Failed to find OVMF config"),
        }
    })
}

/// The firmware, if it is UEFI, and fit for what is asked for.
fn select_firmware(args: &mut Args) -> Result<Option<OvmfConfig>> {
    if args.firmware_type != Some(Firmware::Uefi) {
        return Ok(None);
    }
    let config = match &args.firmware {
        Some(firmware) => load_ovmf_config(firmware)
            .map_err(|e| log_error_errno!(e, "Failed to load firmware descriptor '{firmware}'"))?,
        None => discover_ovmf_config(args)?.0,
    };
    let name = args.firmware.as_ref().unwrap_or(&config.path);

    // The variables would be in the same file as the code then.
    if config.mode.as_deref() == Some("combined") {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "Firmware descriptor '{name}' declares flash mode 'combined', which is not supported."
        ));
    }

    let coco = args.confidential_computing;
    if let Some(feature) = coco_firmware_feature(coco) {
        if !config.has_feature(feature) {
            return Err(log_error_synthetic!(
                Errno::EMEDIUMTYPE,
                "Firmware descriptor '{name}' does not declare the '{feature}' feature, but --coco={coco} requires \
                 firmware built specifically for it."
            ));
        }
        if !config.is_stateless() {
            return Err(log_error_synthetic!(
                Errno::EMEDIUMTYPE,
                "Firmware descriptor '{name}' does not describe stateless firmware, but --coco={coco} requires \
                 stateless firmware."
            ));
        }
        if config.format() != "raw" {
            return Err(log_error_synthetic!(
                Errno::EMEDIUMTYPE,
                "Firmware image '{}' is in {} format, but --coco={coco} requires a raw image.",
                config.path,
                config.format()
            ));
        }
    }

    let sb = config.has_feature("secure-boot");
    if args.firmware_features_include.contains("secure-boot") && !sb {
        return Err(log_error_synthetic!(
            Errno::EMEDIUMTYPE,
            "Secure Boot requested, but selected OVMF firmware doesn't support it."
        ));
    }
    log_debug!(
        "Using OVMF firmware {} Secure Boot support.",
        if sb { "with" } else { "without" }
    );
    Ok(Some(config))
}

fn log_qemu_invocation(config_path: &str, cmd: &QemuCommand) {
    if !log_enabled(LOG_DEBUG) {
        return;
    }
    log_debug!("QEMU config file {config_path}:\n{}", cmd.config);
    log_debug!(
        "Executing: {}",
        quote_command_line(&cmd.cmdline, ShellEscapeFlags::EMPTY)
    );
}

fn start_qemu(
    qemu_binary: &str,
    cmd: &mut QemuCommand,
    master: Option<&OwnedFd>,
) -> Result<KillOnDrop> {
    let child_pty = master
        .map(|fd| {
            let flags = OFlag::O_RDWR | OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
            pty_open_peer(fd.as_fd(), flags)
        })
        .transpose()
        .map_err(|e| log_error_errno!(e, "Failed to open PTY slave"))?;

    let mut flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::CLOSE_ALL_FDS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::LOG
        | ForkFlags::CLOEXEC_OFF
        | ForkFlags::RLIMIT_NOFILE_SAFE;
    let stdio = child_pty.as_ref().map(|fd| [fd.as_raw_fd(); 3]);
    flags.set(ForkFlags::REARRANGE_STDIO, stdio.is_some());
    match pidref_safe_fork_full(qemu_binary, stdio, &mut cmd.pass_fds, flags)? {
        // It may have something to write yet.
        ForkResult::Parent(pidref) => Ok(KillOnDrop {
            pidref,
            signal: libc::SIGTERM,
        }),
        ForkResult::Child(_) => {
            let e = set_unset_env("LANG", Some("C.UTF-8"), false)
                .map_or_else(|e| e, |()| execv(qemu_binary, &cmd.cmdline));
            log_error_errno!(e, "Failed to execve {qemu_binary}");
            // SAFETY: a forked child must not run the exit handlers of its parent.
            unsafe { libc::_exit(libc::EXIT_FAILURE) }
        }
    }
}

/// All of it is sent before the machine starts to run.
fn setup_devices(m: &mut VirtualMachine, config: MachineConfig) -> Result {
    vmspawn_qmp_probe_features(m)?;
    vmspawn_qmp_setup_drives(m, config.drives)?;
    if let Some(network) = config.network {
        vmspawn_qmp_setup_network(m, network, config.network_pcie_port.as_deref())?;
    }
    vmspawn_qmp_setup_virtiofs(m, &config.virtiofs)?;
    if let Some(vsock) = config.vsock {
        vmspawn_qmp_setup_vsock(m, vsock)?;
    }
    vmspawn_qmp_start(m)
}

fn add_signals(m: &mut VirtualMachine) {
    let event = &mut m.daemon.event;
    for signo in [libc::SIGINT, libc::SIGTERM, libc::SIGRTMIN() + 4] {
        let _ = add_signal(
            event,
            signo,
            Rc::new(|m: &mut VirtualMachine, _| shutdown_vm_graceful(m)),
        );
    }
    let _ = add_sigrtmin18(event);
    if let Err(e) = add_memory_pressure(event) {
        log_debug_errno!(
            e,
            "Failed to allocate memory pressure event source, ignoring"
        );
    }
}

/// # Safety
/// `master` stays open until `m` is gone.
unsafe fn setup_forwarder(
    args: &Args,
    m: &mut VirtualMachine,
    master: &OwnedFd,
) -> Result<Option<OscContext>> {
    // In the native mode bytes just pass, it is QEMU that deals with the terminal.
    let flags = match args.console_mode {
        ConsoleMode::Native => PtyForwardFlags::DUMB_TERMINAL | PtyForwardFlags::TRANSPARENT,
        ConsoleMode::ReadOnly => PtyForwardFlags::READ_ONLY,
        _ => PtyForwardFlags::empty(),
    };
    // SAFETY: passed on to the caller.
    unsafe { pty_forward_new(m, master.as_raw_fd(), flags) }
        .map_err(|e| log_error_errno!(e, "Failed to create PTY forwarder"))?;
    let Some(forward) = &mut m.forward else {
        return Ok(None);
    };
    if flags.contains(PtyForwardFlags::DUMB_TERMINAL) {
        return Ok(None);
    }

    let machine = args.machine.as_deref().unwrap_or_default();
    let osc_context = (!terminal_is_dumb()).then(|| {
        let (seq, id) = osc_context_open_vm(machine);
        osc_context_print(&seq);
        OscContext(id)
    });
    match args.background.as_deref() {
        // green
        None => match terminal_tint_color(130.0) {
            Ok(bg) => forward.set_background_color(Some(&bg)),
            Err(e) => {
                log_full_errno_field!(
                    LOG_DEBUG,
                    e,
                    "Failed to determine terminal background color, not tinting."
                );
            }
        },
        Some("") => {}
        Some(bg) => forward.set_background_color(Some(bg)),
    }
    let title = ["Virtual Machine".to_owned(), machine.to_owned()];
    let _ = forward.set_window_title(Some(Glyph::GreenCircle), None, &title);
    Ok(osc_context)
}

/// A second reference to a child of ours, which is still there, since nobody has waited for it.
fn child_reference(child: &PidRef) -> Result<PidRef> {
    pidref_set_pid(child.pid).map_err(|e| log_error_errno!(e, "Failed to allocate pidfd"))
}

fn report_started(args: &Args, pid: &PidRef) {
    let status = format!("STATUS=VM started.\nX_VMSPAWN_LEADER_PID={}", pid.pid);
    let _ = sd_notify(false, &status);
    if !args.notify_ready
        && let Err(e) = sd_notify(false, "READY=1\n")
    {
        log_warning_errno!(e, "Failed to send readiness notification, ignoring");
    }
}

/// Returns our exit status.
#[expect(
    clippy::too_many_lines,
    reason = "one function in vmspawn.c as well, and the order of the steps matters"
)]
pub fn run_virtual_machine(
    args: &mut Args,
    mut kvm_device_fd: Option<OwnedFd>,
    vhost_device_fd: Option<OwnedFd>,
) -> Result<i32> {
    // What is declared first goes last: the snapshot after the machine, and the runtime directory after the helpers, whose
    // sockets are in it.
    let mut _snapshot = None;
    let mut config = MachineConfig::default();
    let _runtime_dir;
    let mut resources = Resources::default();
    let mut cmd = QemuCommand::default();

    let _ = polkit_agent_open();

    let (system_bus, runtime_bus) = connect_buses(args)?;
    let system = args.runtime_scope == RuntimeScope::System;

    let use_kvm = match args.kvm {
        Some(b) => b,
        None => qemu_check_kvm_support()
            .map_err(|e| log_error_errno!(e, "Failed to check for KVM support"))?,
    };
    if args.confidential_computing != ConfidentialComputing::No && !use_kvm {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "--coco= requires KVM, but KVM is not available."
        ));
    }

    let ovmf_config = select_firmware(args)?;

    if let Some(context) = machine_bind_user_prepare(
        None,
        &args.bind_user,
        args.bind_user_shell.as_deref(),
        args.bind_user_shell_copy,
        "/run/vmhost/home",
        &args.bind_user_groups,
    )? {
        bind_user_setup(&context, &mut args.credentials, &mut args.runtime_mounts)?;
    }

    let qemu_binary = find_qemu_binary().map_err(|e| match e {
        Errno::EOPNOTSUPP => {
            log_full_errno_field!(LOG_ERR, e, "Native architecture is not supported by qemu.")
        }
        e => log_error_errno!(e, "Failed to find QEMU binary"),
    })?;

    let machine = args.machine.clone().unwrap_or_default();
    // There may be something left of one that was killed, which does no harm.
    let runtime_dir = runtime_directory_make(args.runtime_scope, "systemd/vmspawn", &machine)
        .map_err(|e| log_error_errno!(e, "Failed to create runtime directory"))?;
    _runtime_dir = RemoveOnDrop(Some(runtime_dir.clone()));
    log_debug!("Using runtime directory: {runtime_dir}");

    let (mut config_file, config_path) = fopen_temporary_child_at(AT_FDCWD, Some(&runtime_dir))
        .map_err(|e| log_error_errno!(e, "Failed to create QEMU config file"))?;
    let _config_path = RemoveOnDrop(Some(config_path.clone()));

    let mut p = Prepare {
        args,
        cmd: &mut cmd,
        config: &mut config,
        resources: &mut resources,
        runtime_dir: &runtime_dir,
    };
    p.machine(ovmf_config.as_ref())?;
    p.cmdline(&qemu_binary);
    p.network()?;
    p.shared_memory()?;

    let use_vsock = match p.args.vsock {
        Some(b) => b,
        None => qemu_check_vsock_support()
            .map_err(|e| log_error_errno!(e, "Failed to check for VSOCK support"))?,
    };
    if !use_kvm && kvm_device_fd.take().is_some() {
        log_warning!("KVM is disabled but fd for /dev/kvm was passed, closing fd and ignoring");
    }
    p.accel(use_kvm, kvm_device_fd.as_ref())?;
    p.confidential_computing()?;

    let mut child_cid = p.args.vsock_cid;
    if use_vsock {
        let fd = open_vhost_vsock(vhost_device_fd)?;
        child_cid = vsock_fix_child_cid(fd.as_fd(), child_cid, &machine)
            .map_err(|e| log_error_errno!(e, "Failed to fix CID for the guest VSOCK socket"))?;
        p.config.vsock = Some(VsockInfo {
            fd,
            cid: child_cid,
            pcie_port: None,
        });
    }

    p.cpu();
    p.console()?;
    p.firmware(ovmf_config.as_ref())?;
    p.kernel()?;
    p.image()?;

    let mut daemon =
        Daemon::new().map_err(|e| log_error_errno!(e, "Failed to get default event loop"))?;
    daemon.set_watchdog();

    let unit = unit_name_mangle_with_suffix(
        &machine,
        Some("as machine name"),
        UnitNameMangle::empty(),
        ".scope",
    )
    .map_err(|e| log_error_errno!(e, "Failed to mangle scope name"))?;
    let sd_socket_activate = find_executable("systemd-socket-activate")
        .map_err(|e| log_error_errno!(e, "Failed to find systemd-socket-activate binary"))?;

    if let Some(mut directory) = p.args.directory.clone() {
        if p.args.ephemeral {
            let (path, lock) = create_ephemeral_snapshot(&directory, p.args.runtime_scope, false)
                .map_err(|e| {
                log_error_errno!(e, "Failed to create ephemeral snapshot of '{directory}'")
            })?;
            directory.clone_from(&path);
            p.args.directory = Some(path.clone());
            _snapshot = Some(Snapshot { path, _lock: lock });
        }
        p.directory(&directory)?;
    }
    p.console_cmdline();
    p.runtime_mounts()?;
    let smbios = p.smbios_dir()?;
    p.tpm(&sd_socket_activate)?;
    p.forward_journal(child_cid)?;
    p.ssh_key()?;
    if use_vsock {
        p.notify_socket()?;
    }
    p.initrd_and_credentials(&smbios)?;
    p.qemu_config_add_qmp_monitor()?;
    p.pcie_root_ports()?;

    config_file
        .write_all(cmd.config.as_bytes())
        .map_err(|e| log_error_errno!(errno_of(&e), "Failed to write QEMU config file"))?;
    drop(config_file);
    cmd.args(["-readconfig", &config_path]);
    if let Some(e) = secure_getenv("SYSTEMD_VMSPAWN_QEMU_EXTRA") {
        let flags = ExtractFlags::CUNESCAPE | ExtractFlags::UNQUOTE;
        strv_split_and_extend_full(&mut cmd.cmdline, &e, None, false, flags)
            .map_err(|e| log_error_errno!(e, "Failed to parse $SYSTEMD_VMSPAWN_QEMU_EXTRA"))?;
    }
    log_qemu_invocation(&config_path, &cmd);

    let master = resources.master.take();
    let child = start_qemu(&qemu_binary, &mut cmd, master.as_ref())?;
    let mut early_console = EarlyConsole(master.as_ref().map(|fd| fd.as_fd()));
    let Some((bridge_fd, _)) = resources.bridge_fds.take() else {
        return Err(Errno::EBADF);
    };

    prepare_device_info(args, &runtime_dir, &mut config)?;

    let mut m = VirtualMachine {
        forward: None,
        daemon,
        bridge: vmspawn_qmp_init(bridge_fd)?,
        varlink_server: None,
        subscribed: Vec::new(),
        pid: child_reference(&child.pidref)?,
        killed: false,
        ssh_info: None,
        exit_status: None,
    };
    // Scope and registration are given up after the main loop.
    m.daemon.close_on_exit = false;
    let qmp = m.bridge.qmp.clone();
    qmp.attach_event(&mut m, 0)
        .map_err(|e| log_error_errno!(e, "Failed to attach QMP client to event loop"))?;
    setup_devices(&mut m, config)?;

    // From now on it is the guest that writes there.
    early_console.0 = None;

    let control_address = vmspawn_varlink_setup(&mut m, &runtime_dir)?;

    if let Some(bus) = &system_bus {
        bus_attach_event(&mut m, bus, 0)
            .map_err(|e| log_error_errno!(e, "Failed to attach system bus to event loop"))?;
    }
    if !system && let Some(bus) = &runtime_bus {
        bus_attach_event(&mut m, bus, 0)
            .map_err(|e| log_error_errno!(e, "Failed to attach user bus to event loop"))?;
    }

    let mut scope_allocated = false;
    if !args.keep_unit
        && let Some(bus) = &runtime_bus
    {
        // As the controller of the scope we are asked by the service manager to stop it.
        bus_match_signal_async_floating(
            &mut m,
            bus,
            Some("org.freedesktop.systemd1"),
            None,
            Some("org.freedesktop.systemd1.Scope"),
            Some("RequestStop"),
            Rc::new(|m: &mut VirtualMachine, _| {
                log_info!("VM termination requested. Exiting.");
                m.daemon.exit(0);
                false
            }),
        )
        .map_err(|e| log_error_errno!(e, "Failed to request RequestStop match"))?;

        if args.register == Some(false) || !system {
            let mut pids = vec![&child.pidref];
            pids.extend(resources.helpers.iter().map(|h| h.pidref()));
            allocate_scope(
                bus,
                &ScopeParameters {
                    machine_name: &machine,
                    pids: &pids,
                    scope: &unit,
                    slice: args.slice.as_deref(),
                    properties: &args.property,
                },
            )?;
            scope_allocated = true;
        }
    }
    if !scope_allocated {
        // As upstream does, which has no use for the name either.
        if system {
            cg_pid_get_unit(0)
        } else {
            cg_pid_get_user_unit(0)
        }
        .map_err(|e| log_error_errno!(e, "Failed to get our own unit"))?;
    }

    let scope = system.then_some(RuntimeScope::System);
    let mut machine_ctx = MachineRegistrationContext::new(scope, system_bus, runtime_bus.clone());
    if args.register != Some(false) {
        let ssh_address = format!("vsock/{child_cid}");
        let reg = MachineRegistration {
            name: &machine,
            id: args.uuid,
            service: "systemd-vmspawn",
            class: "vm",
            pidref: Some(&child.pidref),
            root_directory: args.directory.as_deref(),
            vsock_cid: child_cid,
            ssh_address: (child_cid != libc::VMADDR_CID_ANY).then_some(&ssh_address),
            ssh_private_key_path: resources.ssh_private_key_path.as_deref(),
            control_address: Some(&control_address),
            allocate_unit: !args.keep_unit,
            ..Default::default()
        };
        register_machine_with_fallback_and_log(&mut machine_ctx, &reg, args.register.is_none())?;
    }

    report_started(args, &child.pidref);

    // Nothing needs an authorization anymore, and the terminal is for the machine alone.
    polkit_agent_close();

    if let Some(fd) = resources.notify_socket.take() {
        setup_notify_parent(&mut m, fd).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to setup event loop to handle VSOCK notify events"
            )
        })?;
    }
    if child_cid != libc::VMADDR_CID_ANY {
        m.ssh_info = resources
            .ssh_private_key_path
            .take()
            .map(|private_key_path| SshInfo {
                cid: child_cid,
                private_key_path,
            });
    }
    add_signals(&mut m);

    for helper in &resources.helpers {
        let helper = child_reference(helper.pidref())?;
        add_child(&mut m, helper, Rc::new(on_child_exit))?;
    }
    let qemu = child_reference(&child.pidref)?;
    add_child(&mut m, qemu, Rc::new(on_child_exit))
        .map_err(|e| log_error_errno!(e, "Failed to watch qemu process"))?;

    let _osc_context = match &master {
        // SAFETY: it was there before `m`, so it is dropped after it.
        Some(master) => unsafe { setup_forwarder(args, &mut m, master)? },
        None => None,
    };

    let mut r = event_loop(&mut m);
    if m.daemon.exit_code().is_some() {
        qmp.quit(&mut m);
        vmspawn_varlink_quit(&m);
        // Upstream's forwarder has the last word as well: with a terminal its end counts as success, whatever led to it.
        pty_forward_on_exit(&mut m);
        r = m.daemon.exit_code().unwrap_or(r);
    }
    r.map_err(|e| log_error_errno!(e, "Failed to run event loop"))?;

    if scope_allocated && let Some(bus) = &runtime_bus {
        // Upstream passes the name of the machine as well.
        terminate_scope(bus, &machine);
    }
    unregister_machine_with_fallback_and_log(&machine_ctx, &machine);

    m.forward = None;
    if !use_vsock {
        return Ok(0);
    }
    let Some(exit_status) = m.exit_status else {
        log_debug!("Couldn't retrieve inner EXIT_STATUS from VSOCK");
        return Ok(libc::EXIT_SUCCESS);
    };
    if exit_status != 0 {
        log_warning!("Non-zero exit code received: {exit_status}");
    }
    Ok(exit_status.into())
}
