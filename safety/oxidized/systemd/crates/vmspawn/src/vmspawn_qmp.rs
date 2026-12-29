//! `src/vmspawn/vmspawn-qmp.c`: the devices of the virtual machine, which QEMU is told about after it has started.
//!
//! Commands are sent without waiting for the replies to those before them. What refers to a drive or to a client is held
//! by the callbacks of the commands that concern it.

use std::cell::RefCell;
use std::collections::HashMap;
use std::os::fd::{AsFd, OwnedFd};
use std::rc::Rc;

use indexmap::IndexMap;
use nix::sys::stat::fstat;
use nix::sys::uio::pread;
use sd_basic::errno::errno_is_disconnect;
use sd_basic::ether_addr_util::{EtherAddr, ether_addr_to_string};
use sd_basic::format_util::format_bytes;
use sd_basic::json::json;
use sd_basic::log::{LOG_DEBUG, LOG_ERR};
use sd_basic::stat_util::stat_verify_regular;
use sd_basic::time::USEC_INFINITY;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full_errno_field, log_info,
    log_warning, log_warning_errno,
};
use sd_daemon_shared::varlink_event::VarlinkLink;
use sd_dissect::blockdev_util::blockdev_get_device_size;
use sd_machine_shared::machine_util::DiskType;
use sd_machine_shared::qmp_client::{
    QmpClient, QmpClientArgs, QmpError, QmpResult, qmp_schema_has_member,
};
use sd_shared::log_error_synthetic;
use sd_varlink::json::{Builder, Value};

use crate::vmspawn::VirtualMachine;
use crate::vmspawn_util::{ARCHITECTURE_NEEDS_PCIE_ROOT_PORTS, QEMU_FDSET_MAX};
use crate::vmspawn_varlink;

pub const VMSPAWN_PCIE_HOTPLUG_SPARES: usize = 10;

const SCSI_CONTROLLER: &str = "vmspawn_scsi";

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    struct VmspawnQmpFeatureFlags: u32 {
        const IO_URING = 1 << 0;
        const DISCARD_NO_UNREF = 1 << 1;
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct QmpDriveFlags: u32 {
        const BLOCK_DEVICE = 1 << 0;
        const READ_ONLY = 1 << 1;
        const DISCARD = 1 << 2;
        const NO_FLUSH = 1 << 3;
        const BOOT = 1 << 4;
        const IO_URING = 1 << 5;
        /// Only for qcow2.
        const DISCARD_NO_UNREF = 1 << 6;
        /// A client may take it away or replace what is behind it.
        const REMOVABLE = 1 << 7;
        /// What may change when it is replaced.
        const REPLACE_MUTABLE_MASK =
            Self::BLOCK_DEVICE.bits() | Self::READ_ONLY.bits() | Self::IO_URING.bits();
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    struct BlockDeviceStateFlags: u32 {
        const BLOCKDEV_ADDED = 1 << 0;
        /// There was an error, those that follow from it are no news.
        const ADD_FAILED = 1 << 1;
        const REMOVE_PENDING = 1 << 2;
        const FILE_NODE_ADDED = 1 << 3;
        const REPLACE_PENDING = 1 << 4;
    }
}

type Client = QmpClient<VirtualMachine>;
type Link = VarlinkLink<VirtualMachine>;

/// A disk. Without a link it is there from the start, and a failure ends us. With one a client has asked for it, and is told.
pub struct DriveInfo {
    /// Only for messages.
    pub path: String,
    pub format: &'static str,
    pub disk_type: DiskType,
    pub serial: Option<String>,
    /// The PCIe port to plug it in, if there are any.
    pub pcie_port: Option<String>,
    fd: Option<OwnedFd>,
    /// An unnamed file for what the guest writes, if the image shall stay as it is.
    pub overlay_fd: Option<OwnedFd>,
    /// The least size of the overlay, 0 for that of the image.
    pub grow_to: u64,
    pub flags: QmpDriveFlags,

    /// What clients call it, by default the same as `qmp_device_id`.
    pub id: Option<String>,
    counter: u64,
    qmp_node_name: String,
    qmp_device_id: String,
    /// The node of the file that is currently behind it.
    qmp_file_node_name: Option<String>,
    /// Counts attempts to replace the file.
    file_generation: u64,
    fdset_id: u64,
    state: BlockDeviceStateFlags,
    pub link: Option<Link>,
}

impl DriveInfo {
    pub fn new(path: &str, format: &'static str, disk_type: DiskType, fd: OwnedFd) -> Self {
        Self {
            path: path.to_owned(),
            format,
            disk_type,
            serial: None,
            pcie_port: None,
            fd: Some(fd),
            overlay_fd: None,
            grow_to: 0,
            flags: QmpDriveFlags::empty(),
            id: None,
            counter: 0,
            qmp_node_name: String::new(),
            qmp_device_id: String::new(),
            qmp_file_node_name: None,
            file_generation: 0,
            fdset_id: 0,
            state: BlockDeviceStateFlags::empty(),
            link: None,
        }
    }

    pub fn is_scsi(&self) -> bool {
        matches!(
            self.disk_type,
            DiskType::VirtioScsi | DiskType::VirtioScsiCdrom
        )
    }

    fn id(&self) -> &str {
        self.id.as_deref().unwrap_or("n/a")
    }

    fn driver(&self) -> &'static str {
        file_node_driver(self.flags)
    }

    /// The names under which QEMU knows it.
    fn assign_names(&mut self, counter: u64) {
        self.counter = counter;
        self.qmp_node_name = format!("vmspawn-{counter}-storage");
        self.qmp_device_id = format!("vmspawn-{counter}-disk");
        if self.id.is_none() {
            self.id = Some(self.qmp_device_id.clone());
        }
    }
}

fn file_node_driver(flags: QmpDriveFlags) -> &'static str {
    if flags.contains(QmpDriveFlags::BLOCK_DEVICE) {
        "host_device"
    } else {
        "file"
    }
}

type Drive = Rc<RefCell<DriveInfo>>;

/// A network card. Without any the command line says so.
pub enum NetworkInfo {
    /// QEMU opens the interface.
    TapByName {
        ifname: String,
        mac: EtherAddr,
    },
    TapByFd(OwnedFd),
    User,
}

pub struct VirtiofsInfo {
    /// Of the device, and of the connection to virtiofsd.
    pub id: String,
    pub socket_path: String,
    /// What the guest mounts.
    pub tag: String,
    pub pcie_port: Option<String>,
}

pub struct VsockInfo {
    /// `/dev/vhost-vsock`, with the CID set.
    pub fd: OwnedFd,
    pub cid: u32,
    pub pcie_port: Option<String>,
}

#[derive(Default)]
pub struct MachineConfig {
    pub drives: Vec<DriveInfo>,
    pub network: Option<NetworkInfo>,
    pub network_pcie_port: Option<String>,
    pub virtiofs: Vec<VirtiofsInfo>,
    pub vsock: Option<VsockInfo>,
}

/// What to do when a job in QEMU is done.
type PendingJob = Box<dyn FnOnce(&mut VirtualMachine) -> Result>;

pub struct VmspawnQmpBridge {
    pub qmp: Client,
    pending_jobs: HashMap<String, PendingJob>,
    /// By the ID for clients.
    block_devices: IndexMap<String, Drive>,
    /// Who occupies the ports for devices that are added later.
    hotplug_port_owner: [Option<&'static str>; VMSPAWN_PCIE_HOTPLUG_SPARES],
    scsi_controller_port_idx: Option<usize>,
    scsi_controller_created: bool,
    next_block_counter: u64,
    features: VmspawnQmpFeatureFlags,
    setup_done: bool,
}

impl VmspawnQmpBridge {
    fn allocate_pcie_port(&mut self, owner: &'static str) -> Result<(String, usize)> {
        let Some(i) = self.hotplug_port_owner.iter().position(Option::is_none) else {
            log_debug!("No free PCIe hotplug port available for owner '{owner}'.");
            return Err(Errno::EBUSY);
        };
        self.hotplug_port_owner[i] = Some(owner);
        Ok((format!("vmspawn-hotplug-pci-root-port-{i}"), i))
    }

    fn release_pcie_port(&mut self, idx: Option<usize>) {
        if let Some(idx) = idx {
            self.hotplug_port_owner[idx] = None;
        }
    }

    fn next_block_counter(&mut self) -> u64 {
        let counter = self.next_block_counter;
        self.next_block_counter += 1;
        counter
    }
}

fn strna(error: &QmpError) -> &str {
    error.desc.as_deref().unwrap_or("n/a")
}

fn invoke(
    m: &mut VirtualMachine,
    command: &str,
    args: QmpClientArgs,
    callback: impl FnOnce(&mut VirtualMachine, QmpResult) -> Result + 'static,
) -> Result {
    let qmp = m.bridge.qmp.clone();
    qmp.invoke(m, command, args, |m, _, r| callback(m, r))
}

/// For commands of which only a failure is of interest. While the machine is being set up that ends us.
fn on_qmp_complete(
    label: &'static str,
) -> impl FnOnce(&mut VirtualMachine, QmpResult) -> Result + 'static {
    move |m, r| {
        if let Err(e) = r {
            log_full_errno_field!(LOG_ERR, e.errno, "{label} failed: {}", strna(&e));
            if !m.bridge.setup_done {
                m.daemon.exit_on_failure(Err(e.errno));
            }
        }
        Ok(())
    }
}

/// Passes a descriptor to QEMU, and returns the path and the number by which QEMU knows it then.
fn qmp_fdset_add(
    m: &mut VirtualMachine,
    fd: OwnedFd,
    callback: impl FnOnce(&mut VirtualMachine, QmpResult) -> Result + 'static,
) -> Result<(String, u64)> {
    let id = QEMU_FDSET_MAX + m.bridge.qmp.next_fdset_id();
    let args = QmpClientArgs::with_fd(json!({"fdset-id": id}), fd);
    invoke(m, "add-fd", args, callback)?;
    Ok((format!("/dev/fdset/{id}"), id))
}

/// To be called once a node has opened the descriptor. That one keeps the set alive then, until the node is deleted.
fn qmp_fdset_remove(
    m: &mut VirtualMachine,
    fdset_id: u64,
    callback: impl FnOnce(&mut VirtualMachine, QmpResult) -> Result + 'static,
) -> Result {
    let args = QmpClientArgs::new(json!({"fdset-id": fdset_id}));
    invoke(m, "remove-fd", args, callback)
}

/// The arguments of blockdev-add for the lower node of a drive.
fn qmp_build_blockdev_add_file(
    node_name: &str,
    filename: &str,
    driver: &str,
    flags: QmpDriveFlags,
) -> QmpClientArgs {
    // Not to flush when the guest syncs is only for drives whose data may get lost.
    let cache = json!({"direct": false, "no-flush": flags.contains(QmpDriveFlags::NO_FLUSH)});
    QmpClientArgs::new(
        Builder::new()
            .string("node-name", node_name)
            .string("driver", driver)
            .string("filename", filename)
            .pair_condition(flags.contains(QmpDriveFlags::READ_ONLY), "read-only", true)
            .pair_condition(flags.contains(QmpDriveFlags::IO_URING), "aio", "io_uring")
            .pair("cache", cache),
    )
}

/// The same for the upper node, which refers to the lower one, and to that of another drive if it only has the changes to it.
fn qmp_build_blockdev_add_format(
    node_name: &str,
    format: &str,
    file_node_name: &str,
    backing: Option<&str>,
    flags: QmpDriveFlags,
) -> QmpClientArgs {
    QmpClientArgs::new(
        Builder::new()
            .string("node-name", node_name)
            .string("driver", format)
            .string("file", file_node_name)
            .pair_condition(flags.contains(QmpDriveFlags::READ_ONLY), "read-only", true)
            .pair_condition(flags.contains(QmpDriveFlags::DISCARD), "discard", "unmap")
            .pair_condition(
                flags.contains(QmpDriveFlags::DISCARD_NO_UNREF),
                "discard-no-unref",
                true,
            )
            .non_null("backing", backing),
    )
}

fn qmp_build_device_add(drive: &DriveInfo) -> QmpClientArgs {
    let scsi_bus = format!("{SCSI_CONTROLLER}.0");
    let bus = if drive.is_scsi() {
        Some(scsi_bus.as_str())
    } else {
        drive.pcie_port.as_deref()
    };
    QmpClientArgs::new(
        Builder::new()
            .string("driver", drive.disk_type.qemu_device_driver())
            .string("drive", drive.qmp_node_name.as_str())
            .string("id", drive.qmp_device_id.as_str())
            .pair_condition(drive.flags.contains(QmpDriveFlags::BOOT), "bootindex", 1)
            .non_null("serial", drive.serial.as_deref())
            .non_null("bus", bus),
    )
}

/// The size of the disk that is in an image.
fn get_image_virtual_size(fd: &OwnedFd, format: &str, is_block_device: bool) -> Result<u64> {
    if format == "raw" {
        if is_block_device {
            return blockdev_get_device_size(fd.as_fd());
        }
        let st = fstat(fd).map_err(|e| log_error_errno!(e, "Failed to stat image"))?;
        stat_verify_regular(&st).map_err(|e| {
            log_full_errno_field!(
                LOG_ERR,
                e,
                "Raw device is neither a regular file nor a block device"
            )
        })?;
        return Ok(st.st_size as u64);
    }

    let mut magic = [0; 4];
    let n =
        pread(fd, &mut magic, 0).map_err(|e| log_error_errno!(e, "Failed to read qcow2 magic"))?;
    if n != magic.len() || magic != *b"QFI\xfb" {
        return Err(log_error_synthetic!(
            Errno::EBADMSG,
            "Not a valid qcow2 image (bad magic)"
        ));
    }
    let mut size = [0; 8];
    let n =
        pread(fd, &mut size, 24).map_err(|e| log_error_errno!(e, "Failed to read qcow2 header"))?;
    if n != size.len() {
        return Err(log_error_synthetic!(
            Errno::EIO,
            "Short read on qcow2 header"
        ));
    }
    Ok(u64::from_be_bytes(size))
}

/// The overlay is formatted: puts it on top of the image and plugs in the drive.
fn on_ephemeral_create_concluded(
    m: &mut VirtualMachine,
    drive: &Drive,
    overlay_file_node: &str,
    base_fmt_node: &str,
) -> Result {
    let (fmt_args, device_args) = {
        let d = drive.borrow();
        let flags = d.flags & (QmpDriveFlags::DISCARD | QmpDriveFlags::DISCARD_NO_UNREF);
        let fmt_args = qmp_build_blockdev_add_format(
            &d.qmp_node_name,
            "qcow2",
            overlay_file_node,
            Some(base_fmt_node),
            flags,
        );
        (fmt_args, qmp_build_device_add(&d))
    };
    let r = invoke(m, "blockdev-add", fmt_args, on_add_format_node_stage(drive)).and_then(|()| {
        invoke(
            m,
            "device_add",
            device_args,
            on_add_device_add_complete(drive),
        )
    });
    if let Err(e) = r {
        drive_info_add_fail(m, drive, &e.into());
        return Ok(());
    }
    log_debug!(
        "Queued ephemeral drive completion for '{}'",
        drive.borrow().qmp_device_id
    );
    Ok(())
}

/// An image that is only read, and an unnamed file in the format qcow2 over it. What needs the latter to be formatted follows
/// when that is done.
fn qmp_setup_ephemeral_drive(
    m: &mut VirtualMachine,
    mut drive: DriveInfo,
    overlay_fd: OwnedFd,
) -> Result {
    drive.assign_names(m.bridge.next_block_counter());
    let node = |what: &str| format!("vmspawn-{}-{what}", drive.counter);
    let (base_file_node, base_fmt_node, overlay_file_node) =
        (node("base-file"), node("base-fmt"), node("overlay-file"));
    let job_id = node("overlay-create");
    let path = drive.path.clone();

    let base_fd = drive.fd.take().ok_or(Errno::EBADF)?;
    let is_block_device = drive.flags.contains(QmpDriveFlags::BLOCK_DEVICE);
    let mut virtual_size = get_image_virtual_size(&base_fd, drive.format, is_block_device)?;
    if drive.grow_to > virtual_size {
        log_debug!(
            "Growing ephemeral overlay of '{path}' from {} to {}.",
            format_bytes(virtual_size),
            format_bytes(drive.grow_to)
        );
        virtual_size = drive.grow_to;
    }

    let failed = |what: &str| {
        let message = format!("Failed to send {what}");
        move |e| log_error_errno!(e, "{message}")
    };
    let (base_path, base_fdset_id) = qmp_fdset_add(m, base_fd, on_qmp_complete("add-fd"))
        .map_err(failed(&format!("add-fd for base image '{path}'")))?;
    let (overlay_path, overlay_fdset_id) = qmp_fdset_add(m, overlay_fd, on_qmp_complete("add-fd"))
        .map_err(failed(&format!("add-fd for overlay of '{path}'")))?;

    let mut flags = QmpDriveFlags::READ_ONLY | (drive.flags & QmpDriveFlags::NO_FLUSH);
    flags.set(
        QmpDriveFlags::IO_URING,
        m.bridge.features.contains(VmspawnQmpFeatureFlags::IO_URING),
    );
    let args = qmp_build_blockdev_add_file(&base_file_node, &base_path, drive.driver(), flags);
    invoke(m, "blockdev-add", args, on_qmp_complete("blockdev-add"))
        .map_err(failed(&format!("blockdev-add for base file '{path}'")))?;
    qmp_fdset_remove(m, base_fdset_id, on_qmp_complete("remove-fd"))
        .map_err(failed(&format!("remove-fd for base image '{path}'")))?;

    let args = qmp_build_blockdev_add_format(
        &base_fmt_node,
        drive.format,
        &base_file_node,
        None,
        QmpDriveFlags::READ_ONLY,
    );
    invoke(m, "blockdev-add", args, on_qmp_complete("blockdev-add"))
        .map_err(failed(&format!("blockdev-add for base format '{path}'")))?;

    // io_uring is not for files without a name.
    let args = qmp_build_blockdev_add_file(
        &overlay_file_node,
        &overlay_path,
        "file",
        QmpDriveFlags::NO_FLUSH,
    );
    invoke(m, "blockdev-add", args, on_qmp_complete("blockdev-add"))
        .map_err(failed(&format!("blockdev-add for overlay file '{path}'")))?;
    qmp_fdset_remove(m, overlay_fdset_id, on_qmp_complete("remove-fd"))
        .map_err(failed(&format!("remove-fd for overlay of '{path}'")))?;

    let create = json!({
        "job-id": job_id,
        "options": {
            "driver": "qcow2",
            "file": overlay_file_node,
            "size": virtual_size,
            "backing-file": base_fmt_node,
            "backing-fmt": drive.format,
        },
    });
    if drive.flags.contains(QmpDriveFlags::DISCARD)
        && m.bridge
            .features
            .contains(VmspawnQmpFeatureFlags::DISCARD_NO_UNREF)
    {
        drive.flags |= QmpDriveFlags::DISCARD_NO_UNREF;
    }
    let drive = Rc::new(RefCell::new(drive));
    m.bridge.pending_jobs.insert(
        job_id.clone(),
        Box::new(move |m| {
            on_ephemeral_create_concluded(m, &drive, &overlay_file_node, &base_fmt_node)
        }),
    );
    let args = QmpClientArgs::new(create);
    if let Err(e) = invoke(
        m,
        "blockdev-create",
        args,
        on_qmp_complete("blockdev-create"),
    ) {
        m.bridge.pending_jobs.remove(&job_id);
        return Err(log_error_errno!(
            e,
            "Failed to send blockdev-create for '{path}'"
        ));
    }
    log_debug!("Queued ephemeral drive setup for '{path}' (job {job_id})");
    Ok(())
}

fn reply_qmp_error(link: &Link, error: &QmpError) -> Result {
    if errno_is_disconnect(error.errno) {
        return link.error("io.systemd.MachineInstance.NotConnected", Value::NULL);
    }
    if let Some(desc) = &error.desc {
        log_warning!("QMP error: {desc}");
    }
    link.error_errno(error.errno)
}

/// The same for errors of our own.
fn reply_busy(link: &Link, desc: &str) -> Result {
    let error = QmpError {
        errno: Errno::EBUSY,
        desc: Some(desc.to_owned()),
    };
    reply_qmp_error(link, &error)
}

fn blockdev_del(m: &mut VirtualMachine, node_name: &str, label: &'static str) {
    let args = QmpClientArgs::new(json!({"node-name": node_name}));
    let _ = invoke(m, "blockdev-del", args, on_qmp_complete(label));
}

/// Deletes the nodes of a drive that are there. The upper one goes first, since it refers to the lower one, whose descriptor QEMU
/// closes with it.
fn vmspawn_qmp_block_device_teardown(m: &mut VirtualMachine, drive: &Drive) {
    let (state, node_name, file_node_name) = {
        let d = drive.borrow();
        (
            d.state,
            d.qmp_node_name.clone(),
            d.qmp_file_node_name.clone(),
        )
    };
    if state.contains(BlockDeviceStateFlags::BLOCKDEV_ADDED) {
        blockdev_del(m, &node_name, "teardown blockdev-del format");
    }
    if state.contains(BlockDeviceStateFlags::FILE_NODE_ADDED)
        && let Some(file_node_name) = file_node_name
    {
        blockdev_del(m, &file_node_name, "teardown blockdev-del file");
    }
}

/// Returns whether it was there.
fn bridge_unregister_drive(m: &mut VirtualMachine, drive: &Drive) -> bool {
    let id = drive.borrow().id().to_owned();
    match m.bridge.block_devices.get(&id) {
        Some(d) if Rc::ptr_eq(d, drive) => m.bridge.block_devices.shift_remove(&id).is_some(),
        _ => false,
    }
}

/// The first error of a drive that is being added: removes what is there of it, then tells the client, or ends us.
fn drive_info_add_fail(m: &mut VirtualMachine, drive: &Drive, error: &QmpError) {
    if drive
        .borrow()
        .state
        .contains(BlockDeviceStateFlags::ADD_FAILED)
    {
        return;
    }
    vmspawn_qmp_block_device_teardown(m, drive);
    drive.borrow_mut().state = BlockDeviceStateFlags::ADD_FAILED;
    bridge_unregister_drive(m, drive);

    let link = drive.borrow_mut().link.take();
    if let Some(link) = link {
        let _ = reply_qmp_error(&link, error);
        return;
    }
    log_full_errno_field!(
        LOG_ERR,
        error.errno,
        "Block device '{}' setup failed: {}",
        drive.borrow().id(),
        strna(error)
    );
    m.daemon.exit_on_failure(Err(error.errno));
}

/// For the steps of adding a drive that leave nothing to undo.
fn on_add_observe_stage(
    drive: &Drive,
) -> impl FnOnce(&mut VirtualMachine, QmpResult) -> Result + 'static {
    let drive = drive.clone();
    move |m, r| {
        if let Err(e) = r {
            drive_info_add_fail(m, &drive, &e);
        }
        Ok(())
    }
}

/// For the two steps that create a node. If adding the drive has failed in the meantime nobody else will delete that.
fn on_add_node_stage(
    m: &mut VirtualMachine,
    drive: &Drive,
    r: QmpResult,
    added: BlockDeviceStateFlags,
) {
    if let Err(e) = r {
        drive_info_add_fail(m, drive, &e);
        return;
    }
    let failed = drive
        .borrow()
        .state
        .contains(BlockDeviceStateFlags::ADD_FAILED);
    drive.borrow_mut().state |= added;
    if failed {
        drive.borrow_mut().state = added;
        vmspawn_qmp_block_device_teardown(m, drive);
        drive.borrow_mut().state = BlockDeviceStateFlags::ADD_FAILED;
    }
}

fn on_add_file_node_stage(
    drive: &Drive,
) -> impl FnOnce(&mut VirtualMachine, QmpResult) -> Result + 'static {
    let drive = drive.clone();
    move |m, r| {
        on_add_node_stage(m, &drive, r, BlockDeviceStateFlags::FILE_NODE_ADDED);
        Ok(())
    }
}

fn on_add_format_node_stage(
    drive: &Drive,
) -> impl FnOnce(&mut VirtualMachine, QmpResult) -> Result + 'static {
    let drive = drive.clone();
    move |m, r| {
        on_add_node_stage(m, &drive, r, BlockDeviceStateFlags::BLOCKDEV_ADDED);
        Ok(())
    }
}

fn on_add_device_add_complete(
    drive: &Drive,
) -> impl FnOnce(&mut VirtualMachine, QmpResult) -> Result + 'static {
    let drive = drive.clone();
    move |m, r| {
        if let Err(e) = r {
            drive_info_add_fail(m, &drive, &e);
            return Ok(());
        }
        let mut d = drive.borrow_mut();
        if d.state.contains(BlockDeviceStateFlags::ADD_FAILED) {
            return Ok(());
        }
        if let Some(link) = d.link.take() {
            let _ = link.reply(Value::NULL);
        }
        log_info!("Block device '{}' attached", d.id());
        Ok(())
    }
}

/// If that failed QEMU has nothing of this name, so it can be tried again.
fn on_scsi_controller_complete(m: &mut VirtualMachine, r: QmpResult) -> Result {
    if let Err(e) = r {
        let idx = m.bridge.scsi_controller_port_idx.take();
        m.bridge.release_pcie_port(idx);
        m.bridge.scsi_controller_created = false;
        log_warning!("virtio-scsi-pci controller setup failed: {}", strna(&e));
        if !m.bridge.setup_done {
            m.daemon.exit_on_failure(Err(e.errno));
        }
    }
    Ok(())
}

fn qmp_setup_scsi_controller(m: &mut VirtualMachine) -> Result {
    let (mut port, mut idx) = (None, None);
    if ARCHITECTURE_NEEDS_PCIE_ROOT_PORTS {
        let (name, i) = m
            .bridge
            .allocate_pcie_port(SCSI_CONTROLLER)
            .map_err(|e| match e {
                Errno::EBUSY => log_full_errno_field!(
                    LOG_ERR,
                    e,
                    "No PCIe hotplug ports left for SCSI controller"
                ),
                e => log_error_errno!(
                    e,
                    "Failed to allocate PCIe hotplug port for SCSI controller"
                ),
            })?;
        (port, idx) = (Some(name), Some(i));
    }
    let args = QmpClientArgs::new(
        Builder::new()
            .string("driver", "virtio-scsi-pci")
            .string("id", SCSI_CONTROLLER)
            .non_null("bus", port),
    );
    if let Err(e) = invoke(m, "device_add", args, on_scsi_controller_complete) {
        log_error_errno!(e, "Failed to send SCSI controller device_add");
        m.bridge.release_pcie_port(idx);
        return Err(e);
    }
    log_debug!("Queued virtio-scsi-pci controller setup");
    // Before the reply, so that another drive does not make a second one.
    m.bridge.scsi_controller_port_idx = idx;
    m.bridge.scsi_controller_created = true;
    Ok(())
}

fn add_registered_block_device(m: &mut VirtualMachine, drive: &Drive) -> Result {
    if drive.borrow().is_scsi() && !m.bridge.scsi_controller_created {
        qmp_setup_scsi_controller(m)?;
    }

    let fd = drive.borrow_mut().fd.take().ok_or(Errno::EBADF)?;
    let (fdset_path, fdset_id) = qmp_fdset_add(m, fd, on_add_observe_stage(drive))?;
    let (file_args, format_args, device_args) = {
        let mut d = drive.borrow_mut();
        d.fdset_id = fdset_id;
        let mut file_flags = d.flags & (QmpDriveFlags::READ_ONLY | QmpDriveFlags::NO_FLUSH);
        file_flags.set(
            QmpDriveFlags::IO_URING,
            m.bridge.features.contains(VmspawnQmpFeatureFlags::IO_URING),
        );
        let file_node_name = d.qmp_file_node_name.as_deref().unwrap_or_default();
        (
            qmp_build_blockdev_add_file(file_node_name, &fdset_path, d.driver(), file_flags),
            qmp_build_blockdev_add_format(
                &d.qmp_node_name,
                d.format,
                file_node_name,
                None,
                d.flags,
            ),
            qmp_build_device_add(&d),
        )
    };
    invoke(m, "blockdev-add", file_args, on_add_file_node_stage(drive))?;
    invoke(
        m,
        "blockdev-add",
        format_args,
        on_add_format_node_stage(drive),
    )?;
    qmp_fdset_remove(m, fdset_id, on_add_observe_stage(drive))?;
    invoke(
        m,
        "device_add",
        device_args,
        on_add_device_add_complete(drive),
    )
}

/// `EEXIST` if there is one with that ID.
pub fn vmspawn_qmp_add_block_device(m: &mut VirtualMachine, mut drive: DriveInfo) -> Result {
    drive.assign_names(m.bridge.next_block_counter());
    drive.qmp_file_node_name = Some(format!(
        "vmspawn-{}-file-{}",
        drive.counter, drive.file_generation
    ));
    let id = drive.id().to_owned();
    if m.bridge.block_devices.contains_key(&id) {
        return Err(Errno::EEXIST);
    }
    let drive = Rc::new(RefCell::new(drive));
    m.bridge.block_devices.insert(id, drive.clone());

    let r = add_registered_block_device(m, &drive);
    if r.is_err() {
        drive.borrow_mut().state |= BlockDeviceStateFlags::ADD_FAILED;
        bridge_unregister_drive(m, &drive);
    }
    r
}

/// The checks that come before a drive is taken away or replaced. What this returns as an error the client was told.
fn removable_drive(
    m: &VirtualMachine,
    link: &Link,
    id: &str,
    check: impl FnOnce(&DriveInfo) -> Result,
) -> Result<Drive> {
    let refuse = |error_id: &str| link.error(error_id, Value::NULL).and(Err(Errno::EIO));
    let Some(drive) = m.bridge.block_devices.get(id) else {
        return refuse("io.systemd.MachineInstance.NoSuchStorage");
    };
    let d = drive.borrow();
    if !d.flags.contains(QmpDriveFlags::REMOVABLE) {
        return refuse("io.systemd.MachineInstance.StorageImmutable");
    }
    check(&d)?;
    if !d.state.contains(BlockDeviceStateFlags::BLOCKDEV_ADDED) {
        reply_busy(link, "Block device add pending")?;
    }
    if d.state
        .intersects(BlockDeviceStateFlags::REMOVE_PENDING | BlockDeviceStateFlags::REPLACE_PENDING)
    {
        reply_busy(link, "Block device replace/remove pending")?;
    }
    drop(d);
    Ok(drive.clone())
}

/// Asks the guest to let go of a drive. What is behind it goes in [`vmspawn_qmp_dispatch_device_deleted`].
pub fn vmspawn_qmp_remove_block_device(m: &mut VirtualMachine, link: &Link, id: &str) -> Result {
    let drive = removable_drive(m, link, id, |_| Ok(()))?;
    let args = {
        let mut d = drive.borrow_mut();
        d.link = Some(link.clone());
        d.state |= BlockDeviceStateFlags::REMOVE_PENDING;
        QmpClientArgs::new(json!({"id": d.qmp_device_id}))
    };
    let d = drive.clone();
    let r = invoke(m, "device_del", args, move |_, r| {
        let Some(link) = d.borrow_mut().link.take() else {
            return Ok(());
        };
        match r {
            Ok(_) => link.reply(Value::NULL),
            // It can be tried again.
            Err(e) => {
                d.borrow_mut()
                    .state
                    .remove(BlockDeviceStateFlags::REMOVE_PENDING);
                reply_qmp_error(&link, &e)
            }
        }
    });
    if let Err(e) = r {
        let mut d = drive.borrow_mut();
        d.link = None;
        d.state.remove(BlockDeviceStateFlags::REMOVE_PENDING);
        return link.error_errno(e);
    }
    Ok(())
}

/// The guest has let go of a device.
fn vmspawn_qmp_dispatch_device_deleted(m: &mut VirtualMachine, data: Option<&Value>) {
    let device = data.and_then(|d| d.get("device")).and_then(Value::as_str);
    let Some(device) = device else {
        return;
    };
    let drive = m
        .bridge
        .block_devices
        .values()
        .find(|d| d.borrow().qmp_device_id == device)
        .cloned();
    if let Some(drive) = drive {
        vmspawn_qmp_block_device_teardown(m, &drive);
        bridge_unregister_drive(m, &drive);
    }
}

/// The file that is to take the place of the one behind a drive.
struct ReplaceCtx {
    drive: Drive,
    new_file_node_name: String,
    new_fdset_id: Option<u64>,
    new_flags: QmpDriveFlags,
    old_file_node_name: String,
    failed: bool,
    new_blockdev_added: bool,
}

type Replace = Rc<RefCell<ReplaceCtx>>;

fn replace_done(ctx: &ReplaceCtx) -> Option<Link> {
    let mut d = ctx.drive.borrow_mut();
    d.state.remove(BlockDeviceStateFlags::REPLACE_PENDING);
    d.link.take()
}

/// The first error: removes what is there of the new file, and tells the client.
fn replace_fail(m: &mut VirtualMachine, ctx: &Replace, error: &QmpError) -> Result {
    if std::mem::replace(&mut ctx.borrow_mut().failed, true) {
        return Ok(());
    }
    let ctx = ctx.borrow();
    if ctx.new_blockdev_added {
        blockdev_del(m, &ctx.new_file_node_name, "replace rollback blockdev-del");
    } else if let Some(id) = ctx.new_fdset_id {
        let _ = qmp_fdset_remove(m, id, on_qmp_complete("replace rollback remove-fd"));
    }
    match replace_done(&ctx) {
        Some(link) => reply_qmp_error(&link, error),
        None => Ok(()),
    }
}

fn on_replace_observe_stage(
    ctx: &Replace,
) -> impl FnOnce(&mut VirtualMachine, QmpResult) -> Result + 'static {
    let ctx = ctx.clone();
    move |m, r| match r {
        Ok(_) => Ok(()),
        Err(e) => replace_fail(m, &ctx, &e),
    }
}

fn on_replace_blockdev_add_complete(m: &mut VirtualMachine, ctx: &Replace, r: QmpResult) -> Result {
    if let Err(e) = r {
        return replace_fail(m, ctx, &e);
    }
    let mut ctx = ctx.borrow_mut();
    if ctx.failed {
        // Nobody else will delete it.
        blockdev_del(
            m,
            &ctx.new_file_node_name,
            "replace retroactive blockdev-del",
        );
        return Ok(());
    }
    ctx.new_blockdev_added = true;
    Ok(())
}

/// The drive has the new file. What remains is to delete the old one, whose failure is none of the client's concern.
fn on_replace_blockdev_reopen_complete(
    m: &mut VirtualMachine,
    ctx: &Replace,
    r: QmpResult,
) -> Result {
    if let Err(e) = r {
        return replace_fail(m, ctx, &e);
    }
    let old_file_node_name = {
        let ctx = ctx.borrow();
        let mut d = ctx.drive.borrow_mut();
        d.qmp_file_node_name = Some(ctx.new_file_node_name.clone());
        d.fdset_id = ctx.new_fdset_id.unwrap_or_default();
        let mutable = QmpDriveFlags::REPLACE_MUTABLE_MASK;
        d.flags = (d.flags - mutable) | (ctx.new_flags & mutable);
        ctx.old_file_node_name.clone()
    };

    let args = QmpClientArgs::new(json!({"node-name": old_file_node_name}));
    let c = ctx.clone();
    let r = invoke(m, "blockdev-del", args, move |_, r| {
        let ctx = c.borrow();
        if let Err(e) = r {
            log_warning!(
                "Failed to delete orphaned file node '{}' after replace: {}",
                ctx.old_file_node_name,
                strna(&e)
            );
        }
        if let Some(link) = replace_done(&ctx) {
            let _ = link.reply(Value::NULL);
        }
        log_info!(
            "Block device '{}' backing replaced",
            ctx.drive.borrow().id()
        );
        Ok(())
    });
    if let Err(e) = r {
        log_warning_errno!(
            e,
            "Failed to queue blockdev-del for orphaned file node '{old_file_node_name}'"
        );
        if let Some(link) = replace_done(&ctx.borrow()) {
            let _ = link.reply(Value::NULL);
        }
    }
    Ok(())
}

fn queue_replace(m: &mut VirtualMachine, ctx: &Replace, fd: OwnedFd) -> Result {
    let (new_fdset_path, new_fdset_id) = qmp_fdset_add(m, fd, on_replace_observe_stage(ctx))?;
    ctx.borrow_mut().new_fdset_id = Some(new_fdset_id);

    let (file_args, reopen_args) = {
        let ctx = ctx.borrow();
        let flags = ctx.new_flags;
        let file_args = qmp_build_blockdev_add_file(
            &ctx.new_file_node_name,
            &new_fdset_path,
            file_node_driver(flags),
            flags,
        );
        // This has to name everything that was set when the node was added: what is missing goes back to its default, or is
        // refused.
        let d = ctx.drive.borrow();
        let discard = if flags.contains(QmpDriveFlags::DISCARD) {
            "unmap"
        } else {
            "ignore"
        };
        let options = Builder::new()
            .string("node-name", d.qmp_node_name.as_str())
            .string("driver", d.format)
            .string("file", ctx.new_file_node_name.as_str())
            .boolean("read-only", flags.contains(QmpDriveFlags::READ_ONLY))
            .string("discard", discard)
            .pair_condition(
                flags.contains(QmpDriveFlags::DISCARD_NO_UNREF),
                "discard-no-unref",
                true,
            )
            .build();
        (file_args, QmpClientArgs::new(json!({"options": [options]})))
    };
    let c = ctx.clone();
    invoke(m, "blockdev-add", file_args, move |m, r| {
        on_replace_blockdev_add_complete(m, &c, r)
    })?;
    qmp_fdset_remove(m, new_fdset_id, on_replace_observe_stage(ctx))?;
    let c = ctx.clone();
    invoke(m, "blockdev-reopen", reopen_args, move |m, r| {
        on_replace_blockdev_reopen_complete(m, &c, r)
    })
}

/// Puts another file behind a drive. Of `fd_flags` only `READ_ONLY` and `BLOCK_DEVICE` count.
pub fn vmspawn_qmp_replace_block_device(
    m: &mut VirtualMachine,
    link: &Link,
    id: &str,
    fd: OwnedFd,
    fd_flags: QmpDriveFlags,
) -> Result {
    let drive = removable_drive(m, link, id, |d| {
        // QEMU does not take away the right to write from a device that is in use.
        if !d.flags.contains(QmpDriveFlags::READ_ONLY)
            && fd_flags.contains(QmpDriveFlags::READ_ONLY)
        {
            link.error_errno(Errno::EROFS)?;
        }
        Ok(())
    })?;

    let ctx = {
        let mut d = drive.borrow_mut();
        // Also counts if this fails, so that the names of the next attempt are other ones.
        d.file_generation += 1;
        let derived = QmpDriveFlags::READ_ONLY | QmpDriveFlags::BLOCK_DEVICE;
        let mut new_flags = (d.flags - QmpDriveFlags::REPLACE_MUTABLE_MASK) | (fd_flags & derived);
        if d.disk_type == DiskType::VirtioScsiCdrom {
            new_flags |= QmpDriveFlags::READ_ONLY;
        }
        if m.bridge.features.contains(VmspawnQmpFeatureFlags::IO_URING) {
            new_flags |= QmpDriveFlags::IO_URING;
        }
        d.link = Some(link.clone());
        d.state |= BlockDeviceStateFlags::REPLACE_PENDING;
        Rc::new(RefCell::new(ReplaceCtx {
            drive: drive.clone(),
            new_file_node_name: format!("vmspawn-{}-file-{}", d.counter, d.file_generation),
            new_fdset_id: None,
            new_flags,
            old_file_node_name: d.qmp_file_node_name.clone().unwrap_or_default(),
            failed: false,
            new_blockdev_added: false,
        }))
    };
    if let Err(e) = queue_replace(m, &ctx, fd) {
        // Callbacks that are still to come undo their own step.
        ctx.borrow_mut().failed = true;
        drop(replace_done(&ctx.borrow()));
        return link.error_errno(e);
    }
    Ok(())
}

pub fn vmspawn_qmp_setup_network(
    m: &mut VirtualMachine,
    network: NetworkInfo,
    pcie_port: Option<&str>,
) -> Result {
    let mut mac = None;
    let mut netdev = Builder::new();
    let (network_type, tap_by_fd) = match &network {
        NetworkInfo::User => ("user", false),
        NetworkInfo::TapByName { .. } => ("tap", false),
        NetworkInfo::TapByFd(_) => ("tap", true),
    };
    netdev = netdev.string("type", network_type).string("id", "net0");
    match network {
        NetworkInfo::User => {}
        NetworkInfo::TapByName { ifname, mac: a } => {
            mac = Some(ether_addr_to_string(&a));
            netdev = netdev
                .string("ifname", ifname.as_str())
                .string("script", "no")
                .string("downscript", "no");
        }
        NetworkInfo::TapByFd(fd) => {
            // QEMU keeps it under that name until the interface is gone.
            let args = QmpClientArgs::with_fd(json!({"fdname": "vmspawn_tap"}), fd);
            invoke(m, "getfd", args, on_qmp_complete("getfd"))
                .map_err(|e| log_error_errno!(e, "Failed to send getfd for TAP fd"))?;
            netdev = netdev.string("fd", "vmspawn_tap");
        }
    }
    let args = QmpClientArgs::new(netdev);
    invoke(m, "netdev_add", args, on_qmp_complete("netdev_add"))
        .map_err(|e| log_error_errno!(e, "Failed to send netdev_add"))?;

    let device = Builder::new()
        .string("driver", "virtio-net-pci")
        .string("netdev", "net0")
        .string("id", "nic0")
        .non_null("mac", mac)
        .non_null("bus", pcie_port);
    let args = QmpClientArgs::new(device);
    invoke(m, "device_add", args, on_qmp_complete("device_add"))
        .map_err(|e| log_error_errno!(e, "Failed to send NIC device_add"))?;

    log_debug!(
        "Queued {network_type} network setup{}",
        if tap_by_fd { " (fd via getfd)" } else { "" }
    );
    Ok(())
}

pub fn vmspawn_qmp_setup_virtiofs(m: &mut VirtualMachine, virtiofs: &[VirtiofsInfo]) -> Result {
    for vfs in virtiofs {
        let id = &vfs.id;
        let addr = json!({"type": "unix", "data": {"path": vfs.socket_path}});
        let backend = json!({"type": "socket", "data": {"addr": addr, "server": false}});
        let args = QmpClientArgs::new(json!({"id": id, "backend": backend}));
        invoke(m, "chardev-add", args, on_qmp_complete("chardev-add"))
            .map_err(|e| log_error_errno!(e, "Failed to send chardev-add '{id}'"))?;

        let device = Builder::new()
            .string("driver", "vhost-user-fs-pci")
            .string("id", id.as_str())
            .string("chardev", id.as_str())
            .string("tag", vfs.tag.as_str())
            .unsigned("queue-size", 1024u32)
            .non_null("bus", vfs.pcie_port.as_deref());
        let args = QmpClientArgs::new(device);
        invoke(m, "device_add", args, on_qmp_complete("device_add"))
            .map_err(|e| log_error_errno!(e, "Failed to send virtiofs device_add '{id}'"))?;
        log_debug!("Queued virtiofs device '{id}' (tag={})", vfs.tag);
    }
    Ok(())
}

pub fn vmspawn_qmp_setup_vsock(m: &mut VirtualMachine, vsock: VsockInfo) -> Result {
    let args = QmpClientArgs::with_fd(json!({"fdname": "vmspawn_vsock"}), vsock.fd);
    invoke(m, "getfd", args, on_qmp_complete("getfd"))
        .map_err(|e| log_error_errno!(e, "Failed to send getfd for VSOCK fd"))?;

    let device = Builder::new()
        .string("driver", "vhost-vsock-pci")
        .string("id", "vsock0")
        .unsigned("guest-cid", vsock.cid)
        .string("vhostfd", "vmspawn_vsock")
        .non_null("bus", vsock.pcie_port);
    let args = QmpClientArgs::new(device);
    invoke(m, "device_add", args, on_qmp_complete("device_add"))
        .map_err(|e| log_error_errno!(e, "Failed to send VSOCK device_add"))?;
    log_debug!("Queued vhost-vsock-pci device setup (cid={})", vsock.cid);
    Ok(())
}

pub fn vmspawn_qmp_setup_drives(m: &mut VirtualMachine, drives: Vec<DriveInfo>) -> Result {
    for mut d in drives {
        match d.overlay_fd.take() {
            Some(overlay_fd) => qmp_setup_ephemeral_drive(m, d, overlay_fd)?,
            None => vmspawn_qmp_add_block_device(m, d)?,
        }
    }
    Ok(())
}

/// Whether QEMU can use io_uring shows when a node for it is added. Nodes need a name that starts with a letter.
fn probe_io_uring(m: &mut VirtualMachine) -> Result {
    const NODE_NAME: &str = "vmspawn-io-uring-probe";
    let args = QmpClientArgs::new(json!({
        "node-name": NODE_NAME,
        "driver": "file",
        "filename": "/dev/null",
        "read-only": true,
        "aio": "io_uring",
    }));
    invoke(m, "blockdev-add", args, |m, r| {
        match r {
            Err(QmpError { errno, desc: None }) => {
                return Err(log_debug_errno!(errno, "io_uring probe did not execute"));
            }
            Err(e) => {
                log_debug!("QEMU does not support aio=io_uring: {}", strna(&e));
                return Ok(());
            }
            Ok(_) => {}
        }
        m.bridge.features |= VmspawnQmpFeatureFlags::IO_URING;
        log_debug!("QEMU supports aio=io_uring");
        let args = QmpClientArgs::new(json!({"node-name": NODE_NAME}));
        invoke(m, "blockdev-del", args, |_, r| {
            if let Err(QmpError {
                desc: Some(desc), ..
            }) = r
            {
                log_debug!("Failed to remove io_uring probe node: {desc}");
            }
            Ok(())
        })
    })
}

fn probe_schema(m: &mut VirtualMachine) -> Result {
    invoke(
        m,
        "query-qmp-schema",
        QmpClientArgs::default(),
        |m, r| match r {
            Err(QmpError { errno, desc: None }) => Err(log_debug_errno!(
                errno,
                "query-qmp-schema probe did not execute"
            )),
            Err(e) => {
                log_debug!("query-qmp-schema rejected: {}", strna(&e));
                Ok(())
            }
            Ok(schema) => {
                if qmp_schema_has_member(&schema, "discard-no-unref") {
                    m.bridge.features |= VmspawnQmpFeatureFlags::DISCARD_NO_UNREF;
                    log_debug!("QEMU supports qcow2 discard-no-unref");
                } else {
                    log_debug!("QEMU does not support qcow2 discard-no-unref");
                }
                Ok(())
            }
        },
    )
}

/// A job in QEMU has changed its state. If it is done and we have waited for it, goes on.
fn dispatch_pending_job(m: &mut VirtualMachine, data: Option<&Value>) {
    let text = |key: &str| data.and_then(|d| d.get(key)).and_then(Value::as_str);
    let (Some(job_id), Some("concluded")) = (text("id"), text("status")) else {
        return;
    };
    let Some(job) = m.bridge.pending_jobs.remove(job_id) else {
        return;
    };
    log_debug!("QMP job '{job_id}' concluded, firing continuation");

    let args = QmpClientArgs::new(json!({"id": job_id}));
    let r = invoke(m, "job-dismiss", args, |_, r| {
        if let Err(e) = r {
            log_full_errno_field!(LOG_DEBUG, e.errno, "job-dismiss failed: {}", strna(&e));
        }
        Ok(())
    });
    if let Err(e) = r {
        log_error_errno!(e, "Failed to send job-dismiss for '{job_id}'");
        m.daemon.exit_on_failure(Err(e));
        return;
    }
    if let Err(e) = job(m) {
        log_error_errno!(e, "Job continuation failed");
        m.daemon.exit_on_failure(Err(e));
    }
}

fn on_qmp_event(m: &mut VirtualMachine, event: &str, data: Option<&Value>) {
    if event == "JOB_STATUS_CHANGE" {
        dispatch_pending_job(m, data);
        return;
    }
    if event == "DEVICE_DELETED" {
        vmspawn_qmp_dispatch_device_deleted(m, data);
    }
    vmspawn_varlink::on_qmp_event(m, event, data);
}

/// Takes over the socket to QEMU.
pub fn vmspawn_qmp_init(fd: OwnedFd) -> Result<VmspawnQmpBridge> {
    let qmp = QmpClient::connect_fd(fd)
        .map_err(|e| log_error_errno!(e, "Failed to create QMP client"))?;
    qmp.set_description("vmspawn-qmp-client");
    qmp.bind_event(Rc::new(|m, _, event, data| {
        on_qmp_event(m, event, data);
        Ok(())
    }));
    Ok(VmspawnQmpBridge {
        qmp,
        pending_jobs: HashMap::new(),
        block_devices: IndexMap::new(),
        hotplug_port_owner: [None; VMSPAWN_PCIE_HOTPLUG_SPARES],
        scsi_controller_port_idx: None,
        scsi_controller_created: false,
        next_block_counter: 0,
        features: VmspawnQmpFeatureFlags::empty(),
        setup_done: false,
    })
}

/// Waits for the replies to all commands so far, without the event loop.
fn vmspawn_qmp_bridge_drain(m: &mut VirtualMachine) -> Result {
    let qmp = m.bridge.qmp.clone();
    loop {
        // Callbacks end the event loop on errors, which does not run yet.
        match m.daemon.exit_code() {
            None => {}
            Some(Err(e)) => return Err(e),
            Some(Ok(_)) => {
                return Err(log_error_synthetic!(
                    Errno::ECANCELED,
                    "Exit requested during QMP device setup."
                ));
            }
        }
        if qmp.is_idle() {
            return Ok(());
        }
        let progress = qmp
            .process(m)
            .map_err(|e| log_error_errno!(e, "Failed to process QMP messages"))?;
        if !progress {
            qmp.wait(USEC_INFINITY)
                .map_err(|e| log_error_errno!(e, "Failed to wait for QMP messages"))?;
        }
    }
}

/// Finds out what QEMU can do, before the drives are set up.
pub fn vmspawn_qmp_probe_features(m: &mut VirtualMachine) -> Result {
    probe_io_uring(m).map_err(|e| log_error_errno!(e, "Failed to issue io_uring probe"))?;
    probe_schema(m).map_err(|e| log_error_errno!(e, "Failed to issue schema probe"))?;
    vmspawn_qmp_bridge_drain(m)?;
    if m.bridge.qmp.is_disconnected() {
        return Err(log_error_synthetic!(
            Errno::ECONNRESET,
            "QMP connection dropped during feature probing"
        ));
    }
    Ok(())
}

/// Has the guest run, once QEMU has done everything before that.
pub fn vmspawn_qmp_start(m: &mut VirtualMachine) -> Result {
    invoke(m, "cont", QmpClientArgs::default(), |m, r| {
        if let Err(e) = r {
            log_full_errno_field!(
                LOG_ERR,
                e.errno,
                "Failed to resume QEMU execution: {}",
                strna(&e)
            );
            m.daemon.exit_on_failure(Err(e.errno));
            return Ok(());
        }
        m.bridge.setup_done = true;
        Ok(())
    })
}
