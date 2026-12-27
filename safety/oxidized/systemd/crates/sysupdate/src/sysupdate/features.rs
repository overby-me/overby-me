//! `features`, `enable-feature` and `disable-feature`

use sd_basic::dropin::write_drop_in;
use sd_basic::errno::strerror;
use sd_basic::path_util::path_join;
use sd_basic::string_util::{enabled_disabled, yes_no};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_info, log_warning_errno,
};
use sd_shared::ansi_color::ansi_highlight_green_red;
use sd_shared::format_table::{Cell, CellData, Table, TableErsatz};
use sd_shared::log_error_synthetic;
use sd_varlink::json::{Builder, Value};

use crate::sysupdate_cleanup::ret_gather;
use crate::sysupdate_feature::{Feature, feature_is_suggested};
use crate::sysupdate_util::feature_name_valid;

use super::cmdline::{
    Arguments, context_from_cmdline, dump_json, refuse_definitions, refuse_selection,
};
use super::context::{
    Context, ReadDefinitionsFlags, SelectMode, context_from_base_with_component,
    context_has_default_component, context_list_components, context_load_offline,
};

fn context_get_transfers_for_feature<'a>(c: &'a Context, feature_id: &str) -> Vec<&'a str> {
    c.transfers
        .iter()
        .chain(&c.disabled_transfers)
        .filter(|t| {
            let has = |l: &[String]| l.iter().any(|f| f == feature_id);
            has(&t.features) || has(&t.requisite_features)
        })
        .map(|t| t.id.as_str())
        .collect()
}

pub fn feature_to_json(c: &Context, f: &Feature) -> Value {
    let suggested = feature_is_suggested(f)
        .inspect_err(|e| {
            log_debug_errno!(
                *e,
                "Failed to determine whether feature '{}' is suggested, omitting field",
                f.id
            );
        })
        .ok();
    Builder::new()
        .string("id", f.id.as_str())
        .string_non_empty("description", f.description.as_deref())
        .strv_non_empty("documentation", &f.documentation)
        .string_non_empty("appStream", f.appstream.as_deref())
        .boolean("enabled", f.enabled)
        .tristate_non_null("suggested", suggested)
        .strv_non_empty("transfers", context_get_transfers_for_feature(c, &f.id))
        .build()
}

/// An empty list is nothing to show.
pub(super) fn wrapped_cell(l: &[String]) -> Cell {
    if l.is_empty() {
        Cell::empty()
    } else {
        Cell::strv_wrapped(l.iter().map(String::as_str))
    }
}

pub(super) fn enabled_cell(enabled: bool) -> Cell {
    Cell::new(CellData::BooleanCheckmark(enabled)).color(ansi_highlight_green_red(enabled))
}

pub(super) fn suggested_cell(suggested: Result<bool>) -> Cell {
    suggested.map_or_else(
        |_e| Cell::empty(),
        |suggested| Cell::new(CellData::BooleanCheckmark(suggested)),
    )
}

fn show_feature(c: &Context, args: &Arguments, f: &Feature) -> Result {
    let mut t = Table::new_vertical();
    let mut add = |name: &str, cell: Cell| t.add_many([Cell::field(name), cell]);
    add("Name", Cell::string(f.id.as_str()));
    add("Enabled", Cell::boolean(f.enabled));
    add(
        "Suggested",
        match feature_is_suggested(f) {
            Ok(suggested) => Cell::boolean(suggested),
            Err(e) => Cell::string(format!("error ({})", strerror(e))),
        },
    );
    if let Some(description) = &f.description {
        add("Description", Cell::string(description.as_str()));
    }
    if !f.documentation.is_empty() {
        add("Documentation", wrapped_cell(&f.documentation));
    }
    if let Some(appstream) = &f.appstream {
        add(
            "AppStream",
            Cell::string(appstream.as_str()).url(appstream.as_str()),
        );
    }
    let transfers = context_get_transfers_for_feature(c, &f.id);
    if !transfers.is_empty() {
        add("Transfers", Cell::strv_wrapped(transfers));
    }
    t.print_with_pager(args.json_format_flags, args.pager_flags, args.legend)
}

fn show_features(c: &Context, args: &Arguments) -> Result {
    let mut t = Table::new(&[
        "enabled",
        "suggested",
        "feature",
        "description",
        "documentation",
    ]);
    t.set_ersatz_string(TableErsatz::Dash);
    for f in c.features.values() {
        t.add_many([
            enabled_cell(f.enabled),
            suggested_cell(feature_is_suggested(f)),
            Cell::string(f.id.as_str()),
            Cell::opt_string(f.description.as_deref()),
            wrapped_cell(&f.documentation),
        ]);
    }
    t.print_with_pager(args.json_format_flags, args.pager_flags, args.legend)?;
    if args.legend {
        if t.is_empty() {
            log_info!("No features.");
        } else {
            println!("\n{} features listed.", t.rows() - 1);
        }
    }
    Ok(())
}

pub(super) fn verb_features(argv: &[String], _: usize, args: &mut Arguments) -> Result<i32> {
    let mut c = context_from_cmdline(args);
    refuse_selection(&c, &argv[0], false)?;
    context_load_offline(&mut c, true, ReadDefinitionsFlags::REQUIRES_ANY_TRANSFERS)?;

    if let Some(feature_id) = argv.get(1) {
        let Some(f) = c.features.get(feature_id) else {
            return Err(log_error_synthetic!(
                Errno::ENOENT,
                "Optional feature not found: {feature_id}"
            ));
        };
        if args.json_format_flags.enabled() {
            dump_json(args, &feature_to_json(&c, f))?;
        } else {
            show_feature(&c, args, f)?;
        }
    } else if args.json_format_flags.enabled() {
        let v = Builder::new().strv("features", c.features.keys()).build();
        dump_json(args, &v)?;
    } else {
        show_features(&c, args)?;
    }
    Ok(0)
}

/// The writable directory for drop-ins right next to the definitions, see context_read_definitions().
fn make_dropin_dir(c: &Context) -> String {
    if let Some(definitions) = &c.definitions {
        return definitions.clone();
    }
    let name = match &c.component {
        Some(component) => format!("sysupdate.{component}.d"),
        None => "sysupdate.d".to_string(),
    };
    path_join(&[c.root.as_deref().unwrap_or_default(), "/etc", &name])
}

fn context_component_display(c: &Context) -> &str {
    c.component.as_deref().unwrap_or("<default>")
}

fn select_suggested_features(c: &Context, enable: bool) -> Vec<String> {
    let component = context_component_display(c);
    let mut l = Vec::new();
    for f in c.features.values() {
        match feature_is_suggested(f) {
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to determine if feature '{}' of component '{component}' is suggested, skipping",
                    f.id
                );
            }
            Ok(false) => log_debug!(
                "Feature '{}' of component '{component}' is not suggested, skipping.",
                f.id
            ),
            Ok(true) => {
                log_info!(
                    "{} feature '{}' of component '{component}'.",
                    if enable { "Enabling" } else { "Disabling" },
                    f.id
                );
                l.push(f.id.clone());
            }
        }
    }
    l
}

/// Without a selection on the command line the features are those that were named.
fn context_enable_feature(c: &Context, verb: &str, enable: bool, features: &[String]) -> Result {
    let features = match c.feature_select {
        SelectMode::Explicit => features.to_vec(),
        SelectMode::All => c.features.keys().cloned().collect(),
        SelectMode::Suggested => select_suggested_features(c, enable),
    };
    if features.is_empty() {
        log_debug!("No features selected.");
        return Ok(());
    }

    let dropin_dir = make_dropin_dir(c);
    let mut ret = Ok(());
    for name in &features {
        if !c.features.contains_key(name) {
            let e = log_error_synthetic!(
                Errno::ENOENT,
                "Optional feature not found in component '{}': {name}",
                context_component_display(c)
            );
            ret_gather(&mut ret, Err(e));
            continue;
        }
        // Nobody will name a drop-in 50-systemd-sysupdate-enabled.conf, we assume.
        let data = format!(
            "# Generated via 'systemd-sysupdate {verb}'\n\n[Feature]\nEnabled={}\n",
            yes_no(enable)
        );
        let r = write_drop_in(
            &dropin_dir,
            &format!("{name}.feature"),
            Some(50),
            "systemd-sysupdate-enabled",
            &data,
        );
        match r {
            Ok(()) => log_info!("Feature '{name}' {}.", enabled_disabled(enable)),
            Err(e) => {
                let e = log_error_errno!(e, "Failed to write drop-in for feature '{name}'");
                ret_gather(&mut ret, Err(e));
            }
        }
    }
    ret
}

pub(super) fn verb_enable_feature(argv: &[String], _: usize, args: &mut Arguments) -> Result<i32> {
    let verb = argv[0].as_str();
    let enable = verb == "enable-feature";
    let mut c = context_from_cmdline(args);
    if c.component_select == SelectMode::Suggested {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--component-suggested is not supported for '{verb}'."
        ));
    }
    refuse_definitions(&c, verb)?;

    let features = &argv[1..];
    if features.is_empty() == (c.feature_select == SelectMode::Explicit) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Either specify features as positional parameter or via --feature-all/--feature-suggested, not both."
        ));
    }
    if let Some(name) = features.iter().find(|name| !feature_name_valid(name)) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Feature name invalid: {name}"
        ));
    }

    context_load_offline(&mut c, false, ReadDefinitionsFlags::empty())?;
    if c.component_select == SelectMode::Explicit {
        return context_enable_feature(&c, verb, enable, features).map(|()| 0);
    }

    let component_names = context_list_components(&c)?;
    let has_default_component = context_has_default_component(&c);
    if component_names.is_empty() && !has_default_component {
        log_debug!("No components selected.");
        return Ok(0);
    }
    let mut ret = Ok(());
    if has_default_component {
        ret_gather(&mut ret, context_enable_feature(&c, verb, enable, features));
    }
    for name in component_names {
        let mut cc = context_from_base_with_component(&c, &name);
        let r = context_load_offline(&mut cc, false, ReadDefinitionsFlags::empty())
            .and_then(|()| context_enable_feature(&cc, verb, enable, features));
        ret_gather(&mut ret, r);
    }
    ret.map(|()| 0)
}
