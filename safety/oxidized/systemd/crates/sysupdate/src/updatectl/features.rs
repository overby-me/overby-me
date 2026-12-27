//! `features`, `enable` and `disable`

use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::{Result, log_error_errno, log_info};
use sd_bus::Bus;
use sd_bus_shared::bus_util::bus_log_parse_error;
use sd_shared::ansi_color::ansi_highlight_green_red;
use sd_shared::format_table::{Cell, CellData, Table};
use sd_shared::pretty_print::urlify_enabled;
use sd_varlink::dispatch_table;
use sd_varlink::json::{self, DispatchField, DispatchFlags, FormatFlags, ParseFlags, VariantType};

use crate::sysupdate_util::reboot_now;

use super::update::{do_update, do_vacuum};
use super::{Arguments, SYSUPDATE_HOST_PATH, call_target, get_current_version, log_bus_error};

/// The reply to DescribeFeature().
#[derive(Default)]
struct Feature {
    id: Option<String>,
    description: Option<String>,
    enabled: bool,
    suggested: Option<bool>,
    documentation: Vec<String>,
    appstream: Option<String>,
    transfers: Vec<String>,
}

fn describe_feature(bus: &Bus, feature: &str) -> Result<Feature> {
    const TABLE: &[DispatchField<Feature>] = dispatch_table! { Feature;
        "id", VariantType::String, json::dispatch_string, id, json::MANDATORY;
        "description", VariantType::String, json::dispatch_string, description, json::NULLABLE;
        "enabled", VariantType::Boolean, json::dispatch_bool, enabled, json::MANDATORY;
        "suggested", VariantType::Boolean, json::dispatch_tristate, suggested, json::NULLABLE;
        "documentation", VariantType::Array, json::dispatch_strv, documentation, json::NULLABLE;
        "appStream", VariantType::String, json::dispatch_string, appstream, json::NULLABLE;
        "transfers", VariantType::Array, json::dispatch_strv, transfers, json::NULLABLE;
    };
    let reply = call_target(
        bus,
        SYSUPDATE_HOST_PATH,
        "DescribeFeature",
        &(feature, 0u64),
    )
    .map_err(|e| log_bus_error(&e, Some("host"), "lookup feature"))?;
    let text: &str = reply.read().map_err(bus_log_parse_error)?;
    let v = json::parse(text, ParseFlags::empty())
        .map_err(|e| log_error_errno!(e.errno, "Failed to parse JSON"))?;
    let mut f = Feature::default();
    json::dispatch(&v, TABLE, DispatchFlags::ALLOW_EXTENSIONS, &mut f)
        .map_err(|e| log_error_errno!(e.errno, "Failed to dispatch JSON"))?;
    Ok(f)
}

fn list_features(args: &Arguments) -> Result {
    let bus = args.bus()?;
    let mut t = Table::new(&["", "feature", "description"]);
    t.set_sort(&[1]);

    let reply = call_target(&bus, SYSUPDATE_HOST_PATH, "ListFeatures", &(0u64,))
        .map_err(|e| log_bus_error(&e, Some("host"), "lookup feature"))?;
    let features: Vec<String> = reply.read().map_err(bus_log_parse_error)?;
    for feature in &features {
        let f = describe_feature(&bus, feature)?;
        let mut name = f.id.unwrap_or_default();
        if urlify_enabled() && !f.documentation.is_empty() {
            name += glyph(Glyph::ExternalLink);
        }
        let name = Cell::string(name);
        t.add_many([
            Cell::new(CellData::BooleanCheckmark(f.enabled))
                .color(ansi_highlight_green_red(f.enabled)),
            match f.documentation.first() {
                Some(url) => name.url(url.as_str()),
                None => name,
            },
            Cell::opt_string(f.description),
        ]);
    }
    args.print_table(&mut t)
}

pub(super) fn verb_features(argv: &[String], _: usize, args: &mut Arguments) -> Result<i32> {
    let Some(feature) = argv.get(1) else {
        return list_features(args).map(|()| 0);
    };
    let f = describe_feature(&args.bus()?, feature)?;

    let mut t = Table::new_vertical();
    let mut add = |name: &str, cell: Cell| t.add_many([Cell::field(name), cell]);
    add("Name", Cell::opt_string(f.id));
    add("Enabled", Cell::boolean(f.enabled));
    if let Some(suggested) = f.suggested {
        add("Suggested", Cell::boolean(suggested));
    }
    if let Some(description) = f.description {
        add("Description", Cell::string(description));
    }
    if !f.documentation.is_empty() {
        add("Documentation", Cell::strv_wrapped(f.documentation));
    }
    if let Some(appstream) = f.appstream {
        add("AppStream", Cell::string(appstream.as_str()).url(appstream));
    }
    if !f.transfers.is_empty() {
        add("Transfers", Cell::strv_wrapped(f.transfers));
    }
    t.print_with_pager(FormatFlags::OFF, args.pager_flags, false)
        .map(|()| 0)
}

pub(super) fn verb_enable(argv: &[String], _: usize, args: &mut Arguments) -> Result<i32> {
    let enable = argv[0] == "enable";
    let bus = args.bus()?;
    for feature in &argv[1..] {
        call_target(
            &bus,
            SYSUPDATE_HOST_PATH,
            "SetFeatureEnabled",
            &(feature, i32::from(enable), 0u64),
        )
        .map_err(|e| log_bus_error(&e, Some("host"), "call SetFeatureEnabled"))?;
    }
    if !args.now {
        return Ok(0);
    }

    let did_anything = if enable {
        // The feature becomes part of the current version. That is either what is booted, or an update that is installed
        // and waits for a reboot.
        let version = get_current_version(&bus, SYSUPDATE_HOST_PATH, "host")?;
        do_update(args, &[format!("host@{version}")])?
    } else {
        do_vacuum(&bus, "host", SYSUPDATE_HOST_PATH)?
    };

    let action = if enable { "downloaded" } else { "deleted" };
    if args.reboot && did_anything {
        reboot_now()?;
    } else if did_anything {
        log_info!("Feature(s) {action}.");
    } else {
        log_info!(
            "Nothing {action}{}.",
            if args.reboot { ", skipping reboot" } else { "" }
        );
    }
    Ok(0)
}
