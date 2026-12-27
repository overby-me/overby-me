//! systemd-report-basic: `src/report/report-basic.c` and `report-basic-server.c`

sd_basic::link_shared_library!();

mod varlink_service;

use std::ffi::OsString;
use std::os::fd::AsFd;
use std::process::ExitCode;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::architecture::uname_architecture;
use sd_basic::confidential_virt::detect_confidential_virtualization;
use sd_basic::cpu_set_util::cpus_online;
use sd_basic::env_file::parse_env_file;
use sd_basic::errno::{errno_is_device_absent, errno_is_not_supported, errno_is_privilege};
use sd_basic::fileio::read_virtual_file_at;
use sd_basic::hostname_setup::{GetHostnameFlags, gethostname_full};
use sd_basic::hostname_util::etc_machine_info;
use sd_basic::id128::{sd_id128_get_boot, sd_id128_get_machine};
use sd_basic::limits_util::physical_memory;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::os_util::parse_os_release;
use sd_basic::parse_util::LOADAVG_PRECISION_BITS;
use sd_basic::procfs_util::{procfs_cpu_get_ticks, procfs_memory_get_used, procfs_ticks_to_nsec};
use sd_basic::psi_util::{PressureResource, PressureType, read_resource_pressure};
use sd_basic::string_util::{StringSafeFlags, string_is_safe};
use sd_basic::time::USEC_PER_SEC;
use sd_basic::virt::detect_virtualization;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full_errno, log_warning_errno,
};
use sd_device::Device;
use sd_dissect::blockdev_list::{BlockDevListFlags, blockdev_list};
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::metrics::{
    MetricFamily, MetricFamilyType, metric_build_send, metrics_method_describe, metrics_method_list,
};
use sd_shared::verbs::{Cli, CommandDescription, command};
use sd_varlink::interfaces::varlink_io_systemd_metrics::VL_INTERFACE_IO_SYSTEMD_METRICS;
use sd_varlink::json::{Builder, Value};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{Link, MethodFlags, Server, ServerFlags};

static CLI: Cli<()> = Cli {
    items: &[command(CommandDescription {
        names: &["systemd-report-basic"],
        abstract_: "Generate a report describing the current system.",
        ..CommandDescription::EMPTY
    })],
    options: varlink_service::OPTIONS,
};

type Family = MetricFamily<(), ()>;

const fn family(name: &'static str, description: &'static str, type_: MetricFamilyType) -> Family {
    Family {
        name,
        description,
        type_,
        generate: None,
    }
}

const fn generated(
    name: &'static str,
    description: &'static str,
    type_: MetricFamilyType,
    generate: fn(&Family, &Link<()>, &mut ()) -> Result,
) -> Family {
    Family {
        name,
        description,
        type_,
        generate: Some(generate),
    }
}

macro_rules! os_release {
    ($name:literal) => {
        family(
            concat!("io.systemd.Basic.OSRelease.", $name),
            concat!(
                "Operating system identification (",
                $name,
                "= field from os-release)"
            ),
            MetricFamilyType::String,
        )
    };
}

macro_rules! machine_info {
    ($name:literal) => {
        family(
            concat!("io.systemd.Basic.MachineInfo.", $name),
            concat!(
                "Machine identification (",
                $name,
                "= field from machine-info)"
            ),
            MetricFamilyType::String,
        )
    };
}

macro_rules! smbios {
    ($name:literal) => {
        family(
            concat!("io.systemd.Basic.SMBIOS.", $name),
            concat!(
                "Firmware/hardware identification (",
                $name,
                " field from SMBIOS/DMI)"
            ),
            MetricFamilyType::String,
        )
    };
}

/// Those without a function are sent by the one in front of them that has one.
static FAMILIES: &[Family] = {
    use MetricFamilyType::{Counter, Gauge, String};
    &[
        generated(
            "io.systemd.Basic.Architecture",
            "CPU architecture",
            String,
            architecture_generate,
        ),
        generated(
            "io.systemd.Basic.BootID",
            "Current boot ID",
            String,
            boot_id_generate,
        ),
        generated(
            "io.systemd.Basic.ConfidentialVirtualization",
            "Confidential computing technology",
            String,
            confidential_virtualization_generate,
        ),
        generated(
            "io.systemd.Basic.CPUsOnline",
            "Number of CPUs currently online",
            Gauge,
            cpus_online_generate,
        ),
        generated(
            "io.systemd.Basic.CPUUsage",
            "Aggregate CPU usage across all CPUs in nanoseconds (type=user|system)",
            Counter,
            cpu_usage_generate,
        ),
        family(
            "io.systemd.Basic.CPUWait",
            "Aggregate CPU wait across all CPUs in nanoseconds (type=idle|iowait|steal)",
            Gauge,
        ),
        generated(
            "io.systemd.Basic.DiskReadBytes",
            "Per block device metric: cumulative number of bytes read (partitions, stacked and virtual devices are \
             excluded)",
            Counter,
            disk_io_generate,
        ),
        family(
            "io.systemd.Basic.DiskWriteBytes",
            "Per block device metric: cumulative number of bytes written (partitions, stacked and virtual devices are \
             excluded)",
            Counter,
        ),
        generated(
            "io.systemd.Basic.Hostname",
            "System hostname",
            String,
            hostname_generate,
        ),
        generated(
            "io.systemd.Basic.KernelVersion",
            "Kernel version",
            String,
            kernel_version_generate,
        ),
        generated(
            "io.systemd.Basic.LoadAverage1Min",
            "System load average over the last 1 minute",
            Gauge,
            load_average_generate,
        ),
        family(
            "io.systemd.Basic.LoadAverage5Min",
            "System load average over the last 5 minutes",
            Gauge,
        ),
        family(
            "io.systemd.Basic.LoadAverage15Min",
            "System load average over the last 15 minutes",
            Gauge,
        ),
        generated(
            "io.systemd.Basic.MachineID",
            "Machine ID",
            String,
            machine_id_generate,
        ),
        generated(
            "io.systemd.Basic.MachineInfo.PRETTY_HOSTNAME",
            "Pretty hostname (PRETTY_HOSTNAME= field from machine-info)",
            String,
            machine_info_generate,
        ),
        machine_info!("DEPLOYMENT"),
        machine_info!("LOCATION"),
        machine_info!("TAGS"),
        generated(
            "io.systemd.Basic.MemoryUsedBytes",
            "Memory currently in use (MemTotal minus MemAvailable) in bytes",
            Gauge,
            memory_used_generate,
        ),
        generated(
            "io.systemd.Basic.OSRelease.NAME",
            "Operating system human-readable name (PRETTY_NAME= or NAME= field from os-release)",
            String,
            os_release_generate,
        ),
        os_release!("ID"),
        os_release!("CPE_NAME"),
        os_release!("VARIANT_ID"),
        os_release!("VERSION_ID"),
        os_release!("BUILD_ID"),
        os_release!("IMAGE_VERSION"),
        os_release!("IMAGE_ID"),
        os_release!("SUPPORT_END"),
        os_release!("EXPERIMENT"),
        os_release!("SYSEXT_LEVEL"),
        os_release!("CONFEXT_LEVEL"),
        generated(
            "io.systemd.Basic.PhysicalMemoryBytes",
            "Installed physical memory in bytes",
            Gauge,
            physical_memory_generate,
        ),
        generated(
            "io.systemd.Basic.PressureAvg10",
            "Pressure stall percentage over the last 10s (resource=cpu|memory|io, type=some|full)",
            Gauge,
            pressure_generate,
        ),
        family(
            "io.systemd.Basic.PressureStallSeconds",
            "Cumulative time stalled on a resource, in seconds (resource=cpu|memory|io, type=some|full)",
            Counter,
        ),
        generated(
            "io.systemd.Basic.SMBIOS.SystemManufacturer",
            "Firmware/hardware identification (SystemManufacturer field from SMBIOS/DMI)",
            String,
            smbios_generate,
        ),
        smbios!("SystemProductName"),
        smbios!("SystemVersion"),
        smbios!("SystemSKUNumber"),
        smbios!("SystemFamily"),
        smbios!("SystemSerialNumber"),
        smbios!("SystemUUID"),
        smbios!("BaseBoardManufacturer"),
        smbios!("BaseBoardProduct"),
        smbios!("BaseBoardVersion"),
        smbios!("BaseBoardSerial"),
        smbios!("BaseBoardAssetTag"),
        smbios!("FirmwareVendor"),
        smbios!("FirmwareVersion"),
        smbios!("FirmwareReleaseDate"),
        smbios!("ChassisType"),
        smbios!("ChassisManufacturer"),
        smbios!("ChassisSerialNumber"),
        smbios!("ChassisAssetTagNumber"),
        generated(
            "io.systemd.Basic.SwapBytes",
            "Total configured swap space in bytes",
            Gauge,
            swap_generate,
        ),
        family(
            "io.systemd.Basic.SwapUsedBytes",
            "Swap space currently in use in bytes",
            Gauge,
        ),
        generated(
            "io.systemd.Basic.TPM2.Manufacturer",
            "TPM2 device manufacturer (ID_TPM2_MANUFACTURER property of the tpmrm0 device)",
            String,
            tpm2_generate,
        ),
        family(
            "io.systemd.Basic.TPM2.VendorString",
            "TPM2 device vendor string (ID_TPM2_VENDOR_STRING property of the tpmrm0 device)",
            String,
        ),
        generated(
            "io.systemd.Basic.Virtualization",
            "Virtualization type",
            String,
            virtualization_generate,
        ),
    ]
};

/// The family and those that follow it.
fn from_here(mf: &Family) -> &'static [Family] {
    let i = FAMILIES
        .iter()
        .position(|f| f.name == mf.name)
        .unwrap_or(FAMILIES.len());
    &FAMILIES[i..]
}

fn send(mf: &Family, link: &Link<()>, value: impl Into<Value>) -> Result {
    metric_build_send(mf, link, None, value, None)
}

fn architecture_generate(mf: &Family, link: &Link<()>, _: &mut ()) -> Result {
    send(mf, link, uname_architecture().as_str())
}

fn boot_id_generate(mf: &Family, link: &Link<()>, _: &mut ()) -> Result {
    send(mf, link, sd_id128_get_boot()?.to_string())
}

fn hostname_generate(mf: &Family, link: &Link<()>, _: &mut ()) -> Result {
    let flags = GetHostnameFlags::ALLOW_LOCALHOST | GetHostnameFlags::FALLBACK_DEFAULT;
    send(mf, link, gethostname_full(flags)?)
}

fn kernel_version_generate(mf: &Family, link: &Link<()>, _: &mut ()) -> Result {
    let u = nix::sys::utsname::uname()?;
    send(mf, link, u.release().to_string_lossy().into_owned())
}

fn machine_id_generate(mf: &Family, link: &Link<()>, _: &mut ()) -> Result {
    send(mf, link, sd_id128_get_machine()?.to_string())
}

fn physical_memory_generate(mf: &Family, link: &Link<()>, _: &mut ()) -> Result {
    send(mf, link, physical_memory())
}

fn memory_used_generate(mf: &Family, link: &Link<()>, _: &mut ()) -> Result {
    match procfs_memory_get_used() {
        Ok(used) => send(mf, link, used),
        Err(e) => {
            log_warning_errno!(
                e,
                "Failed to read memory usage from /proc/meminfo, ignoring"
            );
            Ok(())
        }
    }
}

#[expect(clippy::cast_precision_loss, reason = "the same arithmetic as in C")]
fn pressure_generate(mf: &Family, link: &Link<()>, _: &mut ()) -> Result {
    let [avg10, stall_seconds, ..] = from_here(mf) else {
        return Ok(());
    };
    for resource in [
        PressureResource::Memory,
        PressureResource::Cpu,
        PressureResource::Io,
    ] {
        for kind in [PressureType::Some, PressureType::Full] {
            // The kernel always says 0 there.
            if resource == PressureResource::Cpu && kind == PressureType::Full {
                continue;
            }
            let rp = match read_resource_pressure(&format!("/proc/pressure/{resource}"), kind) {
                Ok(rp) => rp,
                Err(e) => {
                    let absent =
                        matches!(e, Errno::ENOENT | Errno::ENODATA) || errno_is_not_supported(e);
                    let level = if absent { LOG_DEBUG } else { LOG_WARNING };
                    log_full_errno!(level, e, "Failed to read {resource} pressure, ignoring");
                    break;
                }
            };
            let fields = Builder::new()
                .string("resource", resource.as_str())
                .string("type", kind.as_str())
                .build();
            let value = rp.avg10 as f64 / f64::from(1 << LOADAVG_PRECISION_BITS);
            metric_build_send(avg10, link, None, value, Some(fields.clone()))?;
            let value = rp.total as f64 / USEC_PER_SEC as f64;
            metric_build_send(stall_seconds, link, None, value, Some(fields))?;
        }
    }
    Ok(())
}

fn cpus_online_generate(mf: &Family, link: &Link<()>, _: &mut ()) -> Result {
    send(mf, link, cpus_online()? as u64)
}

fn cpu_usage_generate(mf: &Family, link: &Link<()>, _: &mut ()) -> Result {
    let [usage, wait, ..] = from_here(mf) else {
        return Ok(());
    };
    let ticks = match procfs_cpu_get_ticks() {
        Ok(ticks) => ticks,
        Err(e) => {
            log_warning_errno!(e, "Failed to read CPU time from /proc/stat, ignoring");
            return Ok(());
        }
    };
    for (type_, mf, value) in [
        ("user", usage, ticks.user + ticks.nice),
        ("system", usage, ticks.system + ticks.irq + ticks.softirq),
        ("idle", wait, ticks.idle),
        ("iowait", wait, ticks.iowait),
        ("steal", wait, ticks.steal),
    ] {
        let fields = Builder::new().string("type", type_).build();
        metric_build_send(mf, link, None, procfs_ticks_to_nsec(value), Some(fields))?;
    }
    Ok(())
}

fn sysinfo() -> Result<libc::sysinfo> {
    // SAFETY: plain integers, for which zero is a value.
    let mut info: libc::sysinfo = unsafe { std::mem::zeroed() };
    // SAFETY: the kernel fills in the structure.
    Errno::result(unsafe { libc::sysinfo(&raw mut info) })
        .map_err(|e| log_debug_errno!(e, "Failed to call sysinfo()"))?;
    Ok(info)
}

#[expect(clippy::cast_precision_loss, reason = "the same arithmetic as in C")]
fn load_average_generate(mf: &Family, link: &Link<()>, _: &mut ()) -> Result {
    const SI_LOAD_SHIFT: u32 = 16;
    let info = sysinfo()?;
    for (mf, load) in from_here(mf).iter().zip(info.loads) {
        send(mf, link, load as f64 / f64::from(1 << SI_LOAD_SHIFT))?;
    }
    Ok(())
}

fn swap_generate(mf: &Family, link: &Link<()>, _: &mut ()) -> Result {
    let info = sysinfo()?;
    let used = info.totalswap.saturating_sub(info.freeswap);
    for (mf, value) in from_here(mf).iter().zip([info.totalswap, used]) {
        send(mf, link, value * u64::from(info.mem_unit))?;
    }
    Ok(())
}

fn disk_io_generate(mf: &Family, link: &Link<()>, _: &mut ()) -> Result {
    use BlockDevListFlags as F;
    for d in blockdev_list(F::IGNORE_VIRTUAL | F::IGNORE_PARTITIONS | F::RW_STATS) {
        for (mf, value) in from_here(mf).iter().zip([d.read_bytes, d.write_bytes]) {
            if let Some(value) = value {
                metric_build_send(mf, link, Some(&d.node), value, None)?;
            }
        }
    }
    Ok(())
}

/// Sends the values that are there, each as a metric of its own family.
fn send_strings(
    mf: &Family,
    link: &Link<()>,
    values: impl IntoIterator<Item = Option<String>>,
) -> Result {
    for (mf, value) in from_here(mf).iter().zip(values) {
        if let Some(value) = value {
            send(mf, link, value)?;
        }
    }
    Ok(())
}

fn os_release_generate(mf: &Family, link: &Link<()>, _: &mut ()) -> Result {
    let fields = parse_os_release(
        None,
        [
            "PRETTY_NAME",
            "NAME",
            "ID",
            "CPE_NAME",
            "VARIANT_ID",
            "VERSION_ID",
            "BUILD_ID",
            "IMAGE_VERSION",
            "IMAGE_ID",
            "SUPPORT_END",
            "EXPERIMENT",
            "SYSEXT_LEVEL",
            "CONFEXT_LEVEL",
        ],
    );
    match fields {
        Ok([pretty_name, name, rest @ ..]) => {
            send_strings(mf, link, std::iter::once(pretty_name.or(name)).chain(rest))
        }
        Err(e) => {
            let level = if e == Errno::ENOENT {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            log_full_errno!(level, e, "Failed to read os-release file, ignoring");
            Ok(())
        }
    }
}

fn machine_info_generate(mf: &Family, link: &Link<()>, _: &mut ()) -> Result {
    match parse_env_file(
        etc_machine_info(),
        ["PRETTY_HOSTNAME", "DEPLOYMENT", "LOCATION", "TAGS"],
    ) {
        Ok(values) => send_strings(mf, link, values),
        Err(e) => {
            let level = if e == Errno::ENOENT {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            log_full_errno!(level, e, "Failed to read machine-info file, ignoring");
            Ok(())
        }
    }
}

/// In the order of the families.
const SMBIOS_FILES: &[&str] = &[
    "sys_vendor",
    "product_name",
    "product_version",
    "product_sku",
    "product_family",
    "product_serial",
    "product_uuid",
    "board_vendor",
    "board_name",
    "board_version",
    "board_serial",
    "board_asset_tag",
    "bios_vendor",
    "bios_version",
    "bios_date",
    "chassis_type",
    "chassis_vendor",
    "chassis_serial",
    "chassis_asset_tag",
];

fn smbios_generate(mf: &Family, link: &Link<()>, _: &mut ()) -> Result {
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let dir_fd = match open("/sys/class/dmi/id", flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(e) => {
            let level = if errno_is_device_absent(e) {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            log_full_errno!(level, e, "Failed to open /sys/class/dmi/id/, ignoring");
            return Ok(());
        }
    };
    let read = |file: &&str| {
        let buf = match read_virtual_file_at(dir_fd.as_fd(), file, None) {
            Ok((buf, _)) => String::from_utf8_lossy(&buf).into_owned(),
            Err(e) => {
                let expected = e == Errno::ENOENT || errno_is_privilege(e);
                let level = if expected { LOG_DEBUG } else { LOG_WARNING };
                log_full_errno!(level, e, "Failed to read SMBIOS field '{file}', ignoring");
                return None;
            }
        };
        let buf = buf.trim_end_matches(['\n', '\r']);
        if buf.is_empty() {
            return None;
        }
        let flags = StringSafeFlags::ALLOW_BACKSLASHES
            | StringSafeFlags::ALLOW_QUOTES
            | StringSafeFlags::ALLOW_GLOBS;
        if !string_is_safe(buf, flags) {
            log_debug!("SMBIOS field '{file}' contains unsafe characters, ignoring.");
            return None;
        }
        Some(buf.to_owned())
    };
    send_strings(mf, link, SMBIOS_FILES.iter().map(read))
}

fn tpm2_generate(mf: &Family, link: &Link<()>, _: &mut ()) -> Result {
    let dev = match Device::new_from_subsystem_sysname("tpmrm", "tpmrm0") {
        Ok(dev) => dev,
        Err(e) => {
            let level = if errno_is_device_absent(e) {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            log_full_errno!(level, e, "Failed to open tpmrm0 device, ignoring");
            return Ok(());
        }
    };
    let read = |property| match dev.property_value(property) {
        Ok(v) => Some(v).filter(|v| !v.is_empty()),
        Err(e) => {
            let level = if e == Errno::ENOENT {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            log_full_errno!(
                level,
                e,
                "Failed to read TPM2 property '{property}', ignoring"
            );
            None
        }
    };
    send_strings(
        mf,
        link,
        ["ID_TPM2_MANUFACTURER", "ID_TPM2_VENDOR_STRING"].map(read),
    )
}

fn confidential_virtualization_generate(mf: &Family, link: &Link<()>, _: &mut ()) -> Result {
    send(mf, link, detect_confidential_virtualization().as_str())
}

fn virtualization_generate(mf: &Family, link: &Link<()>, _: &mut ()) -> Result {
    send(mf, link, detect_virtualization()?.as_str())
}

fn vl_method_list_metrics(
    _: &mut (),
    link: &Link<()>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    metrics_method_list(FAMILIES, link, parameters, &mut ())
}

fn vl_method_describe_metrics(
    _: &mut (),
    link: &Link<()>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    metrics_method_describe(FAMILIES, link, parameters)
}

fn vl_server() -> Result<i32> {
    let vs: Server<()> = varlink_server_new(ServerFlags::empty());
    vs.add_interface(&VL_INTERFACE_IO_SYSTEMD_METRICS)
        .map_err(|e| log_error_errno!(e, "Failed to add Varlink interface"))?;
    vs.bind_method_many(&[
        ("io.systemd.Metrics.List", vl_method_list_metrics),
        ("io.systemd.Metrics.Describe", vl_method_describe_metrics),
    ])
    .map_err(|e| log_error_errno!(e, "Failed to bind Varlink methods"))?;
    vs.loop_auto(&mut ())
        .map_err(|e| log_error_errno!(e, "Failed to run Varlink event loop"))?;
    Ok(0)
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    if varlink_service::parse_argv(&CLI, argv)? {
        vl_server()
    } else {
        Ok(0)
    }
}

fn main() -> ExitCode {
    main_function(run)
}
