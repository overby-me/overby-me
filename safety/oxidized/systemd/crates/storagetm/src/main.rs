//! systemd-storagetm: `src/storagetm/storagetm.c`

sd_basic::link_shared_library!();

mod nvmet;

use std::ffi::OsString;
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd};
use std::process::ExitCode;
use std::rc::Rc;

use indexmap::IndexMap;
use nix::fcntl::OFlag;
use nix::sys::stat::FileStat;
use sd_basic::af_list::af_to_ipv4_ipv6;
use sd_basic::blockdev_util::get_block_device;
use sd_basic::daemon_util::{NOTIFY_STOPPING_MESSAGE, notify_start};
use sd_basic::glyph_util::{Glyph, emoji_enabled, glyph};
use sd_basic::id128::{Id128, sd_id128_get_machine_app_specific};
use sd_basic::in_addr_util::in_addr_to_string;
use sd_basic::mountpoint_util::path_is_mount_point;
use sd_basic::path_util::{filename_is_valid, path_is_valid};
use sd_basic::plymouth_util::plymouth_send_msg;
use sd_basic::socket_address::socket_ipv6_is_enabled;
use sd_basic::string_util::strna;
use sd_basic::terminal_util::{ANSI_HOME_CLEAR, isatty_safe};
use sd_basic::time::USEC_PER_MSEC;
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_info, log_notice, log_warning_errno,
};
use sd_daemon_shared::daemon::{event_loop, set_signal_exit};
use sd_daemon_shared::{Daemon, application};
use sd_device::{
    Device, DeviceAction, DeviceEnumerator, DeviceMonitor, log_device_debug,
    log_device_debug_errno, log_device_error_errno, log_device_warning_errno,
};
use sd_dissect::blockdev_list::{BlockDevListFlags, blockdev_list_print};
use sd_dissect::blockdev_util::{block_device_get_originating, block_device_get_whole_disk};
use sd_event::HasEventLoop;
use sd_machine_shared::local_addresses::{LocalAddress, local_addresses};
use sd_netlink::netlink_types_rtnl::{RTM_DELADDR, RTM_NEWADDR};
use sd_netlink::{EventNetlink, MatchHandler, Netlink};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option, option_long};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

use nvmet::{NvmePort, NvmeSubsystem, nvme_port_add, nvme_subsystem_add};

const NQN_APPLICATION: Id128 = Id128 {
    bytes: 0xb4f94e52b8e245db88846e2ec3f4ef18_u128.to_be_bytes(),
};

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-storagetm"],
    abstract_: "Expose a block device or regular file as NVMe-TCP volume.",
    argspec: &["DEVICE…", "--all", "--list-devices"],
    man_pages: &["systemd-storagetm(8)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long("nqn", "STRING", "Select NQN (NVMe Qualified Name)"),
    option("a", "all", "", "Expose all devices"),
    option_long(
        "list-devices",
        "",
        "List candidate block devices to operate on",
    ),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

struct Args {
    devices: Vec<String>,
    nqn: String,
    /// How often `--all` was specified. Once does not include the disk of the root file system.
    all: u32,
}

/// None if there is nothing left to do.
#[expect(
    clippy::unreachable,
    reason = "the parser only returns what OPTIONS has"
)]
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut nqn = None;
    let mut all = 0;
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "nqn" => {
                if !filename_is_valid(opts.arg()) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "NQN invalid: {}",
                        opts.arg()
                    ));
                }
                nqn = Some(opts.arg().to_owned());
            }
            "all" => all += 1,
            "list-devices" => {
                blockdev_list_print(
                    BlockDevListFlags::SHOW_SYMLINKS | BlockDevListFlags::IGNORE_RAMDISK,
                )?;
                return Ok(None);
            }
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            _ => unreachable!(),
        }
    }

    let devices = opts.args();
    if all > 0 {
        if !devices.is_empty() {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Expects no further arguments if --all/-a is specified."
            ));
        }
    } else if devices.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Expecting device name or --all/-a."
        ));
    } else if let Some(a) = devices.iter().find(|a| !path_is_valid(a)) {
        return Err(log_error_synthetic!(Errno::EINVAL, "Invalid path: {a}"));
    }

    let nqn = match nqn {
        Some(nqn) => nqn,
        // NVM Express Base Specification 2.0c, 4.5 "NVMe Qualified Names"
        None => {
            let id = sd_id128_get_machine_app_specific(NQN_APPLICATION)
                .map_err(|e| log_error_errno!(e, "Failed to get machine ID"))?;
            format!("nqn.2023-10.io.systemd:storagetm.{id}")
        }
    };
    Ok(Some(Args { devices, nqn, all }))
}

/// What tells devices apart: the number of a device node, the inode of a file.
type DeviceKey = (libc::mode_t, u64, u64);

fn device_key(st: &FileStat) -> DeviceKey {
    match st.st_mode & libc::S_IFMT {
        kind @ (libc::S_IFBLK | libc::S_IFCHR) => (kind, st.st_rdev, 0),
        kind => (kind, st.st_dev, st.st_ino),
    }
}

struct Context {
    /// First, so that the ports go before the subsystems that are linked to them.
    ipv4_port: Option<NvmePort>,
    ipv6_port: Option<NvmePort>,
    subsystems: IndexMap<DeviceKey, NvmeSubsystem>,
    daemon: Daemon<Self>,
    monitor: Option<DeviceMonitor>,
    display_refresh_scheduled: bool,
    args: Args,
}

application!(Context, daemon);

/// For lists of the addresses at which something is available.
fn report_addresses(addresses: &[LocalAddress], mut line: impl FnMut(&'static str, &LocalAddress)) {
    for (i, a) in addresses.iter().enumerate() {
        let last = i + 1 == addresses.len();
        line(
            glyph(if last {
                Glyph::TreeRight
            } else {
                Glyph::TreeBranch
            }),
            a,
        );
    }
}

fn emoji(code: Glyph) -> String {
    if emoji_enabled() {
        format!("{} ", glyph(code))
    } else {
        String::new()
    }
}

fn get_local_addresses(family: i32) -> Result<Vec<LocalAddress>> {
    local_addresses(None, 0, family)
        .map_err(|e| log_error_errno!(e, "Failed to determine local IP addresses"))
}

fn nvme_port_report(port: &NvmePort, plymouth_done: &mut bool) -> Result {
    let addresses = get_local_addresses(port.ip_family)?;
    log_notice!(
        "NVMe-TCP: {} {}Listening on {} (port {})",
        glyph(Glyph::ArrowRight),
        emoji(Glyph::World),
        af_to_ipv4_ipv6(port.ip_family).unwrap_or_default(),
        port.portnr
    );
    let command = |a: &LocalAddress| {
        format!(
            "nvme connect-all -t tcp -a {} -s {}",
            in_addr_to_string(a.address),
            port.portnr
        )
    };
    report_addresses(&addresses, |g, a| {
        log_info!("          {g} Try for all devices: {}", command(a));
    });
    if !*plymouth_done && let Some(a) = addresses.first() {
        let _ = plymouth_send_msg(&command(a), true);
        *plymouth_done = true;
    }
    Ok(())
}

impl Context {
    fn ports(&self) -> impl Iterator<Item = &NvmePort> {
        self.ipv4_port.iter().chain(&self.ipv6_port)
    }

    fn nvme_subsystem_report(&self, subsystem: &NvmeSubsystem) -> Result {
        let addresses = get_local_addresses(libc::AF_UNSPEC)?;
        log_notice!(
            "NVMe-TCP: {} {}{} ({})",
            glyph(Glyph::ArrowRight),
            emoji(Glyph::ComputerDisk),
            subsystem.name,
            subsystem.device
        );
        report_addresses(&addresses, |g, a| {
            let port = if a.address.is_ipv4() {
                &self.ipv4_port
            } else {
                &self.ipv6_port
            };
            if let Some(port) = port {
                log_info!(
                    "          {g} Try for specific device: nvme connect -t tcp -n '{}' -a {} -s {}",
                    subsystem.name,
                    in_addr_to_string(a.address),
                    port.portnr
                );
            }
        });
        Ok(())
    }

    /// IPv4 comes first, so it is what Plymouth shows: it has little space, and that is easier to type off.
    fn report_ports(&self) {
        let mut plymouth_done = false;
        for port in self.ports() {
            let _ = nvme_port_report(port, &mut plymouth_done);
        }
        if !plymouth_done {
            let _ = plymouth_send_msg("Network disconnected.", true);
        }
    }

    fn link_and_report(&self, s: &NvmeSubsystem) -> Result {
        for port in self.ports() {
            port.link_subsystem(s)?;
        }
        let _ = self.nvme_subsystem_report(s);
        Ok(())
    }

    /// Once is enough to never expose the disk that the root file system is on. If that cannot be found out, no.
    fn device_is_allowed(&self, d: &Device) -> bool {
        if self.args.all >= 2 {
            return true;
        }
        let devname = match d.devname() {
            Ok(n) => n,
            Err(e) => {
                log_device_error_errno!(d, e, "Failed to get device name");
                return true;
            }
        };
        let root_devnum = match get_block_device("/") {
            Ok(Some(d)) => d,
            Ok(None) => return true,
            Err(e) => {
                log_warning_errno!(e, "Failed to get backing device of the root file system");
                return false;
            }
        };
        let root_device = match Device::new_from_devnum('b', root_devnum) {
            Ok(d) => d,
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to get root block device, assuming device '{devname}' is same as root device"
                );
                return false;
            }
        };
        match device_is_same(&device_track_back(&root_device), &device_track_back(d)) {
            Ok(same) => !same,
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to determine if root device and device '{devname}' are the same, assuming they are"
                );
                false
            }
        }
    }

    fn device_added(&mut self, device: &Device) -> Result {
        let sysname = device
            .sysname()
            .map_err(|e| log_device_error_errno!(device, e, "Failed to get device name"))?;
        log_device_debug!(device, "new block device '{sysname}'");
        if ["loop", "ram", "zram"]
            .iter()
            .any(|p| sysname.starts_with(p))
        {
            return Ok(());
        }
        let devname = device
            .devname()
            .map_err(|e| log_device_error_errno!(device, e, "Failed to get device node path"))?;
        let devnum = device.devnum().map_err(|e| {
            log_device_error_errno!(device, e, "Failed to get major/minor from device")
        })?;
        if self.subsystems.contains_key(&(libc::S_IFBLK, devnum, 0)) {
            log_debug!("Device '{devname}' already seen.");
            return Ok(());
        }
        if !self.device_is_allowed(device) {
            log_device_debug!(
                device,
                "Not exposing device '{devname}', as it is backed by root disk."
            );
            return Ok(());
        }
        let fd = match device.open(OFlag::O_RDWR | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK) {
            Ok(fd) => fd,
            Err(e) => {
                log_device_warning_errno!(
                    device,
                    e,
                    "Failed to open newly acquired device '{devname}', ignoring device"
                );
                return Ok(());
            }
        };
        let s = nvme_subsystem_add(&self.args.nqn, &devname, Some(fd), Some(device))?;
        self.link_and_report(&s)?;
        self.subsystems.insert(device_key(&s.device_stat), s);
        Ok(())
    }

    fn device_removed(&mut self, device: &Device) -> Result {
        let devnum = device.devnum().map_err(|e| {
            log_device_error_errno!(device, e, "Failed to get major/minor from device")
        })?;
        if let Some(s) = self.subsystems.shift_remove(&(libc::S_IFBLK, devnum, 0)) {
            log_device_debug!(device, "removed block device '{}'", s.name);
            for port in self.ports() {
                let _ = port.unlink_subsystem(&s);
            }
        }
        Ok(())
    }

    fn on_display_refresh(&mut self) {
        self.display_refresh_scheduled = false;
        let mut stderr = std::io::stderr();
        if isatty_safe(stderr.as_fd()) {
            let _ = stderr.write_all(ANSI_HOME_CLEAR.as_bytes());
        }
        self.report_ports();
        for s in self.subsystems.values() {
            let _ = self.nvme_subsystem_report(s);
        }
    }
}

/// The whole disk that a device is on, below encryption and the like.
fn device_track_back(d: &Device) -> Device {
    let devname = d.devname().ok();
    let originating = match block_device_get_originating(d, true) {
        Ok(o) => Some(o),
        Err(e) => {
            if e != Errno::ENOENT {
                log_device_debug_errno!(
                    d,
                    e,
                    "Failed to get originating device for '{}', ignoring",
                    strna(devname.as_deref())
                );
            }
            None
        }
    };
    let below = originating.as_ref().unwrap_or(d);
    block_device_get_whole_disk(below).unwrap_or_else(|e| {
        log_device_debug_errno!(
            d,
            e,
            "Failed to get whole device for '{}', ignoring",
            strna(devname.as_deref())
        );
        below.clone()
    })
}

fn device_is_same(a: &Device, b: &Device) -> Result<bool> {
    Ok(a.devnum()? == b.devnum()?)
}

/// Devices that come from now on, and then those that are there.
fn watch_devices(c: &mut Context) -> Result {
    let mut monitor = DeviceMonitor::new()
        .map_err(|e| log_error_errno!(e, "Failed to allocate device monitor"))?;
    monitor.filter_add_match_subsystem_devtype("block", Some("disk"));
    monitor
        .start()
        .map_err(|e| log_error_errno!(e, "Failed to start device monitor"))?;
    let fd = monitor.fd().as_raw_fd();
    c.monitor = Some(monitor);
    c.event_loop()
        .add_io(
            fd,
            libc::EPOLLIN as u32,
            Rc::new(|c: &mut Context, _, _| {
                if let Some(monitor) = &mut c.monitor
                    && let Some(device) = monitor.receive()?
                {
                    let _ = if device.is_for_action(DeviceAction::Remove) {
                        c.device_removed(&device)
                    } else {
                        c.device_added(&device)
                    };
                }
                Ok(())
            }),
        )
        .map_err(|e| log_error_errno!(e, "Failed to attach device monitor to event loop"))?;

    let mut enumerator = DeviceEnumerator::new();
    enumerator.add_match_subsystem("block", true);
    enumerator.add_match_property("DEVTYPE", Some("disk"));
    enumerator.add_nomatch_sysname("loop*");
    for device in enumerator.devices() {
        if device.is_processed().unwrap_or(false) {
            let _ = c.device_added(&device);
        }
    }
    Ok(())
}

/// Shows the new addresses once there was some time for more of them to change.
fn watch_addresses(c: &mut Context) -> Result {
    let on_address_change: MatchHandler<Context> = Rc::new(|c, message| {
        if let Err(e) = message.rtnl_get_family() {
            log_warning_errno!(
                e,
                "Failed to get address family from netlink address message, ignoring"
            );
            return Ok(true);
        }
        if !c.display_refresh_scheduled {
            let scheduled = c.event_loop().add_time_relative(
                libc::CLOCK_MONOTONIC,
                750 * USEC_PER_MSEC,
                0,
                Rc::new(|c: &mut Context, _, _| {
                    c.on_display_refresh();
                    Ok(())
                }),
            );
            match scheduled {
                Ok(_) => c.display_refresh_scheduled = true,
                Err(e) => {
                    log_warning_errno!(e, "Failed to schedule display refresh, ignoring");
                }
            }
        }
        Ok(true)
    });
    let rtnl = Netlink::open().map_err(|e| log_error_errno!(e, "Failed to connect to netlink"))?;
    let rtnl = EventNetlink::new(rtnl);
    rtnl.attach_event(c, 0)
        .map_err(|e| log_error_errno!(e, "Failed to attach netlink socket to event loop"))?;
    rtnl.add_match(
        RTM_NEWADDR,
        Rc::clone(&on_address_change),
        "storagetm-newaddr",
    )
    .map_err(|e| log_error_errno!(e, "Failed to subscribe to RTM_NEWADDR events"))?;
    rtnl.add_match(RTM_DELADDR, on_address_change, "storagetm-deladdr")
        .map_err(|e| log_error_errno!(e, "Failed to subscribe to RTM_DELADDR events"))?;
    Ok(())
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };

    // Outside of the unit it might not be there yet.
    let configfs = path_is_mount_point("/sys/kernel/config").map_err(|e| {
        log_error_errno!(
            e,
            "Failed to check if the configfs filesystem is mounted at /sys/kernel/config/"
        )
    })?;
    if !configfs {
        return Err(log_error_synthetic!(
            Errno::ENOENT,
            "The configfs filesystem must be mounted at /sys/kernel/config/ to be able to use systemd-storagetm"
        ));
    }

    let daemon = Daemon::new().map_err(|e| log_error_errno!(e, "Failed to allocate event loop"))?;
    let mut c = Context {
        ipv4_port: None,
        ipv6_port: None,
        subsystems: IndexMap::new(),
        daemon,
        monitor: None,
        display_refresh_scheduled: false,
        args,
    };
    set_signal_exit(&mut c)
        .map_err(|e| log_error_errno!(e, "Failed to install exit signal handlers"))?;

    for i in &c.args.devices {
        let subsys = nvme_subsystem_add(&c.args.nqn, i, None, None)?;
        let key = device_key(&subsys.device_stat);
        if c.subsystems.contains_key(&key) {
            log_warning_errno!(Errno::EEXIST, "Duplicate device '{i}' specified, skipping");
            continue;
        }
        c.subsystems.insert(key, subsys);
    }

    let mut plymouth_done = false;
    let port = nvme_port_add(&c.args.nqn, libc::AF_INET)?;
    let _ = nvme_port_report(c.ipv4_port.insert(port), &mut plymouth_done);
    if socket_ipv6_is_enabled() {
        let port = nvme_port_add(&c.args.nqn, libc::AF_INET6)?;
        let _ = nvme_port_report(c.ipv6_port.insert(port), &mut plymouth_done);
    }
    if !plymouth_done {
        let _ = plymouth_send_msg("Network disconnected.", true);
    }
    for s in c.subsystems.values() {
        c.link_and_report(s)?;
    }

    if c.args.all > 0 {
        watch_devices(&mut c)?;
    }
    watch_addresses(&mut c)?;

    if isatty_safe(std::io::stdin().as_fd()) {
        log_info!("Hit Ctrl-C to exit target mode.");
    }
    let _notify = notify_start(
        "READY=1\nSTATUS=Exposing disks in target mode...",
        NOTIFY_STOPPING_MESSAGE,
    );
    let r = event_loop(&mut c).map_err(|e| log_error_errno!(e, "Failed to run event loop"))?;
    log_info!("Exiting target mode.");
    Ok(r)
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}
