//! `src/analyze/analyze-plot.c`

use sd_basic::build::GIT_VERSION;
use sd_basic::os_util::os_release_pretty_name;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::time::{USEC_PER_MSEC, USEC_PER_SEC, Usec, format_timespan, timestamp_is_set};
use sd_basic::unit_def::UnitDependency;
use sd_basic::{
    Result, log_debug_errno, log_debug_errno_field, log_error_errno, log_error_errno_field,
};
use sd_bus::Bus;
use sd_bus_shared::bus_map_properties::{BusPropertiesMap, bus_map_all_properties};
use sd_bus_shared::bus_property;
use sd_bus_shared::bus_util::bus_connect_transport;
use sd_shared::format_table::{Cell, CellData, Table};

use sd_varlink::json::FormatFlags;

use crate::analyze::{Args, ClosingBus, SYSTEMD1, acquire_bus_full};
use crate::analyze_time_data::{
    BootTimes, UnitTimes, acquire_boot_times, acquire_time_data, pretty_boot_time,
};

const SCALE_Y: f64 = 20.0;

const HEADER: &str = r#"<?xml version="1.0" standalone="no"?>
<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd">
"#;

const COMMENT: &str = "\
<!-- This file is a systemd-analyze SVG file. It is best rendered in a   -->
<!-- browser such as Chrome, Chromium or Firefox. Other applications     -->
<!-- that render these files properly but much slower are ImageMagick,   -->
<!-- gimp, inkscape, etc. To display the files on your system, just      -->
<!-- point your browser to this file.                                    -->
";

const STYLE: &str = r#"<defs>
  <style type="text/css">
    <![CDATA[
      rect       { stroke-width: 1; stroke-opacity: 0; }
      rect.background   { fill: rgb(255,255,255); }
      rect.activating   { fill: rgb(255,0,0); fill-opacity: 0.7; }
      rect.active       { fill: rgb(200,150,150); fill-opacity: 0.7; }
      rect.deactivating { fill: rgb(150,100,100); fill-opacity: 0.7; }
      rect.kernel       { fill: rgb(150,150,150); fill-opacity: 0.7; }
      rect.initrd       { fill: rgb(150,150,150); fill-opacity: 0.7; }
      rect.firmware     { fill: rgb(150,150,150); fill-opacity: 0.7; }
      rect.loader       { fill: rgb(150,150,150); fill-opacity: 0.7; }
      rect.userspace    { fill: rgb(150,150,150); fill-opacity: 0.7; }
      rect.security     { fill: rgb(144,238,144); fill-opacity: 0.7; }
      rect.generators   { fill: rgb(102,204,255); fill-opacity: 0.7; }
      rect.unitsload    { fill: rgb( 82,184,255); fill-opacity: 0.7; }
      rect.box   { fill: rgb(240,240,240); stroke: rgb(192,192,192); }
      line       { stroke: rgb(64,64,64); stroke-width: 1; }
//    line.sec1  { }
      line.sec5  { stroke-width: 2; }
      line.sec01 { stroke: rgb(224,224,224); stroke-width: 1; }
      text       { font-family: Verdana, Helvetica; font-size: 14px; }
      text.left  { font-family: Verdana, Helvetica; font-size: 14px; text-anchor: start; }
      text.right { font-family: Verdana, Helvetica; font-size: 14px; text-anchor: end; }
      text.sec   { font-size: 10px; }
    ]]>
   </style>
</defs>
"#;

#[derive(Default)]
struct HostInfo {
    hostname: Option<String>,
    kernel_name: Option<String>,
    kernel_release: Option<String>,
    kernel_version: Option<String>,
    os_pretty_name: Option<String>,
    virtualization: Option<String>,
    architecture: Option<String>,
}

static HOSTNAME_MAP: &[BusPropertiesMap<HostInfo>] = &[
    bus_property!("Hostname", "s", hostname),
    bus_property!("KernelName", "s", kernel_name),
    bus_property!("KernelRelease", "s", kernel_release),
    bus_property!("KernelVersion", "s", kernel_version),
    bus_property!("OperatingSystemPrettyName", "s", os_pretty_name),
];

static MANAGER_MAP: &[BusPropertiesMap<HostInfo>] = &[
    bus_property!("Virtualization", "s", virtualization),
    bus_property!("Architecture", "s", architecture),
];

fn acquire_host_info(bus: &Bus, args: &Args) -> Result<HostInfo> {
    let mut host = HostInfo::default();

    // hostnamed is on the system bus only.
    let own;
    let system_bus = if args.runtime_scope == RuntimeScope::System {
        Some(bus)
    } else {
        own = bus_connect_transport(args.transport, args.host.as_deref(), RuntimeScope::System)
            .map_err(|e| log_debug_errno!(e, "Failed to connect to system bus, ignoring"))
            .map(ClosingBus)
            .ok();
        own.as_deref()
    };
    if let Some(bus) = system_bus
        && let Err(e) = bus_map_all_properties(
            bus,
            "org.freedesktop.hostname1",
            "/org/freedesktop/hostname1",
            HOSTNAME_MAP,
            &mut host,
        )
    {
        log_debug_errno_field!(
            e,
            "Failed to get host information from systemd-hostnamed, ignoring: {e}"
        );
    }

    bus_map_all_properties(
        bus,
        SYSTEMD1,
        "/org/freedesktop/systemd1",
        MANAGER_MAP,
        &mut host,
    )
    .map_err(|e| {
        log_error_errno_field!(
            e.errno(),
            "Failed to get host information from systemd: {e}"
        )
    })?;
    Ok(host)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "a double is exact up to 2^53 µs after the boot, which is 285 years"
)]
fn float(n: u64) -> f64 {
    n as f64
}

/// What the lines below the time axis are drawn with. Times are in µs, and before the kernel they are negative.
struct Svg {
    /// Pixels per µs.
    scale_x: f64,
    width: f64,
}

impl Svg {
    fn bar(&self, class: &str, x1: f64, x2: f64, y: i32) {
        println!(
            "  <rect class=\"{class}\" x=\"{:.3}\" y=\"{:.3}\" width=\"{:.3}\" height=\"{:.3}\" />",
            self.scale_x * x1,
            SCALE_Y * f64::from(y),
            self.scale_x * (x2 - x1),
            SCALE_Y - 1.0
        );
    }

    /// `left` means that the text begins there, else it ends there.
    fn text(&self, left: bool, x: f64, y: i32, text: &str) {
        println!(
            "  <text class=\"{}\" x=\"{:.3}\" y=\"{:.3}\">{text}</text>",
            if left { "left" } else { "right" },
            self.scale_x * x + if left { 5.0 } else { -5.0 },
            SCALE_Y * f64::from(y) + 14.0
        );
    }

    fn graph_box(&self, height: f64, begin: f64, end: f64) {
        println!(
            "<rect class=\"box\" x=\"0\" y=\"0\" width=\"{:.3}\" height=\"{:.3}\" />",
            self.scale_x * (end - begin),
            SCALE_Y * height
        );

        // A line for every tenth of a second.
        let first = (begin / 100_000.0) as i32;
        for (n, i) in (first..)
            .map(|n| (n, f64::from(n) * 100_000.0))
            .take_while(|(_, i)| *i <= end)
        {
            let class = match n {
                _ if n % 50 == 0 => "sec5",
                _ if n % 10 == 0 => "sec1",
                _ => "sec01",
            };
            let x = self.scale_x * i;
            println!(
                "  <line class=\"{class}\" x1=\"{x:.3}\" y1=\"0\" x2=\"{x:.3}\" y2=\"{:.3}\" />",
                SCALE_Y * height
            );
            if class != "sec01" {
                println!(
                    "  <text class=\"sec\" x=\"{x:.3}\" y=\"{:.3}\" >{:.1}s</text>",
                    -5.0,
                    0.000_001 * i
                );
            }
        }
    }

    fn plot_unit_times(&self, u: &UnitTimes, y: i32) {
        println!("<g>");
        print!("<title>");
        plot_tooltip(u);
        println!("</title>");
        let times = [u.activating, u.activated, u.deactivating, u.deactivated].map(float);
        for (pair, class) in times
            .windows(2)
            .zip(["activating", "active", "deactivating"])
        {
            self.bar(class, pair[0], pair[1], y);
        }

        let left = float(u.activating) * self.scale_x < self.width / 2.0;
        let text = if u.time > 0 {
            format!("{} ({})", u.name, format_timespan(u.time, USEC_PER_MSEC))
        } else {
            u.name.clone()
        };
        self.text(left, float(u.activating), y, &text);
        println!("</g>");
    }

    fn legend(&self, mut y: i32, security: bool) {
        println!("<g transform=\"translate(20,100)\">");
        for (class, text) in [
            ("activating", "Activating"),
            ("active", "Active"),
            ("deactivating", "Deactivating"),
            ("security", "Setting up security module"),
            ("generators", "Generators"),
            ("unitsload", "Loading unit files"),
        ] {
            if class == "security" && !security {
                continue;
            }
            self.bar(class, 0.0, 300_000.0, y);
            self.text(true, 400_000.0, y, text);
            y += 1;
        }
        println!("</g>\n");
    }
}

fn plot_tooltip(ut: &UnitTimes) {
    println!("{}:", ut.name);
    for (what, t) in [("Activating", ut.activating), ("Activated", ut.activated)] {
        println!("{what}: {}.{:06}", t / USEC_PER_SEC, t % USEC_PER_SEC);
    }
    for (d, units) in [
        (UnitDependency::After, &ut.after),
        (UnitDependency::Before, &ut.before),
        (UnitDependency::Requires, &ut.requires),
        (UnitDependency::Requisite, &ut.requisite),
        (UnitDependency::Wants, &ut.wants),
        (UnitDependency::Conflicts, &ut.conflicts),
        (UnitDependency::Upholds, &ut.upholds),
    ] {
        if units.is_empty() {
            continue;
        }
        println!("\n{d}:");
        for s in units {
            println!("  {s}");
        }
    }
}

fn limit_times_to_boot(boot: &BootTimes, u: &mut UnitTimes) {
    let end = boot.finish_time;
    if u.deactivated > u.activating
        && u.deactivated <= end
        && u.activated == 0
        && u.deactivating == 0
    {
        u.activated = u.deactivated;
        u.deactivating = u.deactivated;
    }
    if u.activated < u.activating || u.activated > end {
        u.activated = end;
    }
    if u.deactivating < u.activated || u.deactivating > end {
        u.deactivating = end;
    }
    if u.deactivated < u.deactivating || u.deactivated > end {
        u.deactivated = end;
    }
}

fn print_host(host: &HostInfo) {
    let or_empty = |s: &Option<String>| s.clone().unwrap_or_default();
    print!(
        "<text x=\"20\" y=\"30\">{} {} ({} {} {}) {} {}</text>",
        os_release_pretty_name(host.os_pretty_name.as_deref(), None),
        or_empty(&host.hostname),
        or_empty(&host.kernel_name),
        or_empty(&host.kernel_release),
        or_empty(&host.kernel_version),
        or_empty(&host.architecture),
        or_empty(&host.virtualization)
    );
}

fn produce_plot_as_svg(
    args: &Args,
    mut times: Vec<UnitTimes>,
    host: Option<&HostInfo>,
    boot: &BootTimes,
    pretty_times: &str,
) {
    let scale_x = 0.1 * args.svg_timescale / 1000.0;
    let mut width = scale_x * float(boot.firmware_time + boot.finish_time);
    if width < 800.0 {
        width = 800.0;
    }
    if timestamp_is_set(boot.loader_time) && width < 1000.0 {
        width = 1000.0;
    }

    times.retain(|u| u.activating <= boot.finish_time);
    for u in &mut times {
        // If there is no room to the left of it, the text goes to the right, where the picture has to be wide enough.
        let text_width = 8.0 * float(u.name.len() as u64);
        let text_start = float(boot.firmware_time + u.activating) * scale_x;
        if text_width > text_start && text_width + text_start > width {
            width = text_width + text_start;
        }
        limit_times_to_boot(boot, u);
    }

    let phases = [
        boot.firmware_time > boot.loader_time,
        timestamp_is_set(boot.loader_time),
        timestamp_is_set(boot.initrd_time),
        timestamp_is_set(boot.kernel_done_time),
    ];
    let m = float((1 + phases.into_iter().filter(|p| *p).count() + times.len()) as u64);
    let svg = Svg { scale_x, width };

    print!("{HEADER}");
    println!(
        "<svg width=\"{:.0}px\" height=\"{:.0}px\" version=\"1.1\" xmlns=\"http://www.w3.org/2000/svg\">\n",
        80.0 + width,
        150.0 + m * SCALE_Y + 5.0 * SCALE_Y
    );
    println!("{COMMENT}");
    println!("<!-- This plot was generated by systemd-analyze version {GIT_VERSION:<16.16} -->\n");
    println!("{STYLE}");

    println!("<rect class=\"background\" width=\"100%\" height=\"100%\" />");
    print!("<text x=\"20\" y=\"50\">{pretty_times}</text>");
    if let Some(host) = host {
        print_host(host);
    }

    println!(
        "<g transform=\"translate({:.3},100)\">",
        20.0 + scale_x * float(boot.firmware_time)
    );
    let begin = if boot.soft_reboots_count > 0 {
        0.0
    } else {
        -float(boot.firmware_time)
    };
    svg.graph_box(m, begin, float(boot.finish_time));

    let mut y = 0;
    let (firmware, loader) = (-float(boot.firmware_time), -float(boot.loader_time));
    let bar = |class, start: Usec, end: Usec, y| svg.bar(class, float(start), float(end), y);
    if timestamp_is_set(boot.firmware_time) {
        svg.bar("firmware", firmware, loader, y);
        svg.text(true, firmware, y, "firmware");
        y += 1;
    }
    if timestamp_is_set(boot.loader_time) {
        svg.bar("loader", loader, 0.0, y);
        svg.text(true, loader, y, "loader");
        y += 1;
    }
    if timestamp_is_set(boot.kernel_done_time) {
        bar("kernel", 0, boot.kernel_done_time, y);
        svg.text(true, 0.0, y, "kernel");
        y += 1;
    }
    if timestamp_is_set(boot.initrd_time) {
        bar("initrd", boot.initrd_time, boot.userspace_time, y);
        for (class, start, finish) in [
            (
                "security",
                boot.initrd_security_start_time,
                boot.initrd_security_finish_time,
            ),
            (
                "generators",
                boot.initrd_generators_start_time,
                boot.initrd_generators_finish_time,
            ),
            (
                "unitsload",
                boot.initrd_unitsload_start_time,
                boot.initrd_unitsload_finish_time,
            ),
        ] {
            if start < finish {
                bar(class, start, finish, y);
            }
        }
        svg.text(true, float(boot.initrd_time), y, "initrd");
        y += 1;
    }
    if boot.soft_reboots_count > 0 {
        bar("soft-reboot", 0, boot.userspace_time, y);
        svg.text(true, 0.0, y, "soft-reboot");
        y += 1;
    }

    let userspace = boot.userspace_time;
    let (before, after) = times.split_at(times.partition_point(|u| u.activating < userspace));
    for u in before {
        svg.plot_unit_times(u, y);
        y += 1;
    }

    bar("active", userspace, boot.finish_time, y);
    let security = timestamp_is_set(boot.security_start_time);
    if security {
        bar(
            "security",
            boot.security_start_time,
            boot.security_finish_time,
            y,
        );
    }
    bar(
        "generators",
        boot.generators_start_time,
        boot.generators_finish_time,
        y,
    );
    bar(
        "unitsload",
        boot.unitsload_start_time,
        boot.unitsload_finish_time,
        y,
    );
    svg.text(true, float(userspace), y, "systemd");
    if args.detailed_svg {
        let text = format!(
            "{}.{:03}s",
            userspace / USEC_PER_SEC,
            userspace % USEC_PER_SEC / USEC_PER_MSEC
        );
        svg.text(false, float(userspace), y, &text);
    }
    y += 1;

    for u in after {
        svg.plot_unit_times(u, y);
        y += 1;
    }
    println!("</g>");

    svg.legend(y + 1, security);
    println!("</svg>");
}

fn show_table(args: &Args, table: &mut Table, word: &str) -> Result {
    if !table.is_empty() {
        table.set_header(args.legend);
        let r = if args.json_format_flags.enabled() {
            table.print_json(args.json_format_flags | FormatFlags::COLOR_AUTO)
        } else {
            table.print()
        };
        r.map_err(|e| log_error_errno!(e, "Failed to print table"))?;
    }
    if args.legend {
        if table.is_empty() {
            println!("No {word}.");
        } else {
            println!("\n{} {word} listed.", table.rows() - 1);
        }
    }
    Ok(())
}

fn produce_plot_as_text(args: &Args, times: Vec<UnitTimes>, boot: &BootTimes) -> Result {
    let mut table = Table::new(&[
        "name",
        "activated",
        "activating",
        "time",
        "deactivated",
        "deactivating",
    ]);
    for mut u in times {
        limit_times_to_boot(boot, &mut u);
        table.add(Cell::string(u.name));
        for t in [
            u.activated,
            u.activating,
            u.time,
            u.deactivated,
            u.deactivating,
        ] {
            table.add(Cell::new(CellData::TimespanMsec(t)));
        }
    }
    show_table(args, &mut table, "Units")
}

pub fn verb_plot(_argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    let mut use_full_bus = args.runtime_scope == RuntimeScope::System;
    let bus = acquire_bus_full(args, &mut use_full_bus)?;
    let boot = acquire_boot_times(&bus, args, true)?;
    let mut times = acquire_time_data(&bus, &boot)?;
    if times.is_empty() {
        return Ok(0);
    }
    times.sort_by_key(|u| u.activating);

    if args.json_format_flags.enabled() || args.table {
        produce_plot_as_text(args, times, &boot)?;
    } else {
        let pretty_times = pretty_boot_time(&bus, &boot);
        let host = if use_full_bus || args.runtime_scope != RuntimeScope::System {
            Some(acquire_host_info(&bus, args)?)
        } else {
            None
        };
        produce_plot_as_svg(args, times, host.as_ref(), &boot, &pretty_times);
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_limited_to_the_boot() {
        let boot = BootTimes {
            finish_time: 100,
            ..Default::default()
        };
        // Activating, activated, deactivating, deactivated.
        for (times, limited) in [
            ([10, 20, 0, 0], [10, 20, 100, 100]),
            ([10, 20, 30, 40], [10, 20, 30, 40]),
            ([10, 20, 30, 140], [10, 20, 30, 100]),
            ([10, 0, 0, 0], [10, 100, 100, 100]),
            // Failed before it was active.
            ([10, 0, 0, 40], [10, 40, 40, 40]),
            // Of an earlier activation.
            ([10, 120, 3, 4], [10, 100, 100, 100]),
        ] {
            let mut u = UnitTimes {
                activating: times[0],
                activated: times[1],
                deactivating: times[2],
                deactivated: times[3],
                ..Default::default()
            };
            limit_times_to_boot(&boot, &mut u);
            assert_eq!(
                [u.activating, u.activated, u.deactivating, u.deactivated],
                limited
            );
        }
    }
}
