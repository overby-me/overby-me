//! `components`, `enable-component` and `disable-component`

use sd_basic::dropin::write_drop_in;
use sd_basic::path_util::path_join;
use sd_basic::string_util::{enabled_disabled, yes_no};
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_info, log_warning_errno};
use sd_shared::ansi_color::ansi_highlight;
use sd_shared::format_table::{Cell, Table, TableErsatz};
use sd_shared::log_error_synthetic;
use sd_varlink::json::Builder;

use crate::sysupdate_util::component_name_valid;

use super::cmdline::{
    Arguments, context_from_cmdline, dump_json, refuse_definitions, refuse_selection,
};
use super::context::{
    Context, ReadDefinitionsFlags, SelectMode, context_component_is_suggested,
    context_from_base_with_component, context_has_default_component, context_list_components,
    context_load_offline,
};
use super::features::{enabled_cell, suggested_cell, wrapped_cell};

fn load_component(base: &Context, name: &str) -> Result<Context> {
    let mut c = context_from_base_with_component(base, name);
    context_load_offline(&mut c, false, ReadDefinitionsFlags::empty())?;
    Ok(c)
}

pub(super) fn verb_components(argv: &[String], _: usize, args: &mut Arguments) -> Result<i32> {
    let mut c = context_from_cmdline(args);
    refuse_selection(&c, &argv[0], false)?;
    refuse_definitions(&c, &argv[0])?;
    context_load_offline(&mut c, false, ReadDefinitionsFlags::empty())?;
    let component_names = context_list_components(&c)
        .map_err(|e| log_error_errno!(e, "Failed to enumerate components"))?;
    let has_default_component = context_has_default_component(&c);

    if args.json_format_flags.enabled() {
        let v = Builder::new()
            .boolean("default", has_default_component)
            .strv("components", &component_names)
            .build();
        return dump_json(args, &v).map(|()| 0);
    }
    if !has_default_component && component_names.is_empty() {
        log_info!("No components defined.");
        return Ok(0);
    }

    let mut t = Table::new(&[
        "enabled",
        "suggested",
        "component",
        "description",
        "documentation",
    ]);
    t.set_ersatz_string(TableErsatz::Dash);
    if has_default_component {
        t.add_many([
            Cell::empty(),
            Cell::empty(),
            Cell::string("<default>").color(ansi_highlight()),
            Cell::string("Default Component"),
            Cell::empty(),
        ]);
    }
    for name in &component_names {
        // Whatever is wrong with it was logged.
        let Ok(cc) = load_component(&c, name) else {
            continue;
        };
        let definition = &cc.component_definition;
        t.add_many([
            enabled_cell(definition.enabled),
            suggested_cell(context_component_is_suggested(&cc)),
            Cell::string(name.as_str()),
            Cell::opt_string(definition.description.as_deref()),
            wrapped_cell(&definition.documentation),
        ]);
    }
    t.print_with_pager(args.json_format_flags, args.pager_flags, args.legend)
        .map(|()| 0)
}

/// What the command line names, if it does not select components in another way.
fn components_from_cmdline(c: &Context, argv: &[String]) -> Result<Vec<String>> {
    let names = argv[1..].to_vec();
    if !names.is_empty() {
        if c.component.is_some() || c.component_select != SelectMode::Explicit {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Either specify component names as positional parameter or via --component=/--component-all/--component-suggested, not both."
            ));
        }
        return Ok(names);
    }
    if c.component_select == SelectMode::Explicit && c.component.is_none() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "No component specified."
        ));
    }
    Ok(c.component.iter().cloned().collect())
}

fn select_suggested_components(c: &Context, names: Vec<String>, enable: bool) -> Vec<String> {
    names
        .into_iter()
        .filter(|name| {
            let Ok(cc) = load_component(c, name) else {
                return false;
            };
            match context_component_is_suggested(&cc) {
                Err(e) => {
                    log_warning_errno!(
                        e,
                        "Failed to determine whether '{name}' is suggested, skipping"
                    );
                    false
                }
                Ok(false) => {
                    log_debug!("Component '{name}' is not suggested, skipping.");
                    false
                }
                Ok(true) => {
                    log_info!(
                        "{} '{name}'.",
                        if enable { "Enabling" } else { "Disabling" }
                    );
                    true
                }
            }
        })
        .collect()
}

pub(super) fn verb_enable_component(
    argv: &[String],
    _: usize,
    args: &mut Arguments,
) -> Result<i32> {
    let verb = argv[0].as_str();
    let enable = verb == "enable-component";
    let mut c = context_from_cmdline(args);
    if c.feature_select != SelectMode::Explicit {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--feature-all/--feature-suggested is not supported for '{verb}'."
        ));
    }
    refuse_definitions(&c, verb)?;
    let mut names = components_from_cmdline(&c, argv)?;
    if let Some(name) = names.iter().find(|name| !component_name_valid(name)) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Component name invalid: {name}"
        ));
    }

    context_load_offline(&mut c, false, ReadDefinitionsFlags::empty())?;
    let component_names = context_list_components(&c)?;
    match c.component_select {
        SelectMode::Explicit => {
            if let Some(name) = names.iter().find(|name| !component_names.contains(name)) {
                return Err(log_error_synthetic!(
                    Errno::ENOENT,
                    "Component not found: {name}"
                ));
            }
        }
        SelectMode::All => names = component_names,
        SelectMode::Suggested => names = select_suggested_components(&c, component_names, enable),
    }
    if names.is_empty() {
        log_info!("No components selected.");
        return Ok(0);
    }

    // The definition of a component is right in the configuration directories, and so are its drop-ins.
    let dropin_dir = path_join(&[c.root.as_deref().unwrap_or_default(), "/etc"]);
    for name in &names {
        // Nobody will name a drop-in 50-systemd-sysupdate-enabled.conf, we assume.
        let data = format!(
            "# Generated via 'systemd-sysupdate {verb}'\n\n[Component]\nEnabled={}\n",
            yes_no(enable)
        );
        write_drop_in(
            &dropin_dir,
            &format!("sysupdate.{name}.component"),
            Some(50),
            "systemd-sysupdate-enabled",
            &data,
        )
        .map_err(|e| log_error_errno!(e, "Failed to write drop-in for component '{name}'"))?;
        log_info!("Component '{name}' {}.", enabled_disabled(enable));
    }
    Ok(0)
}
