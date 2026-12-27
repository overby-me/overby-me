//! What a run works on: the options, the definitions, and the versions that were found.

use std::os::fd::OwnedFd;
use std::rc::Rc;

use nix::mount::MntFlags;

use sd_basic::condition::{Condition, ConditionType};
use sd_basic::conf_files::{ConfFile, ConfFilesFlags, conf_files_list_strv_full};
use sd_basic::conf_parser::{
    ConfigParseFlags, ParseContext, config_item_perf_lookup, config_parse_bool,
    config_parse_standard_file_with_dropins_full, config_parse_string, config_parse_tristate,
};
use sd_basic::constants::conf_paths;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::image_policy::ImagePolicy;
use sd_basic::mount_util::umount_recursive;
use sd_basic::{Errno, Result, log_debug, log_error, log_error_errno, log_info, log_warning};
use sd_dissect::dissect_image::{DissectImageFlags, mount_image_privately_interactively};
use sd_dissect::loop_util::LoopDevice;
use sd_shared::log_error_synthetic;

use crate::sysupdate_cache::WebCache;
use crate::sysupdate_config::{
    Definition, config_parse_condition, config_parse_url_specifiers_many,
};
use crate::sysupdate_feature::{Features, feature_read_definition, is_suggested};
use crate::sysupdate_resource::resource_load_instances;
use crate::sysupdate_transfer::{Transfer, transfer_read_definition, transfer_resolve_paths};
use crate::sysupdate_update_set::UpdateSet;
use crate::sysupdate_util::get_component_list;

use super::update_sets::context_discover_update_sets;

/// Which features or components an operation is about.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SelectMode {
    /// Only those that are named.
    #[default]
    Explicit,
    All,
    Suggested,
}

/// `sysupdate.NAME.component`
#[derive(Debug)]
pub struct Component {
    pub description: Option<String>,
    pub documentation: Vec<String>,
    pub enabled: bool,
    suggest: Option<bool>,
    suggest_on: Vec<Condition>,
}

/// Unmounts and removes the directory.
pub(super) struct MountedDir(String);

impl Drop for MountedDir {
    fn drop(&mut self) {
        let _ = umount_recursive(&self.0, MntFlags::empty());
        let _ = std::fs::remove_dir(&self.0);
    }
}

pub struct Context {
    // The options.
    pub definitions: Option<String>,
    pub sync: bool,
    /// `u64::MAX` leaves it to the definitions.
    pub instances_max: u64,
    pub root: Option<String>,
    pub image: Option<String>,
    pub reboot: bool,
    pub cleanup: Option<bool>,
    pub component: Option<String>,
    pub component_select: SelectMode,
    pub feature_select: SelectMode,
    pub verify: Option<bool>,
    pub image_policy: Option<ImagePolicy>,
    pub offline: bool,
    pub transfer_source: Option<String>,

    // Dropped in this order.
    pub(super) mounted_dir: Option<MountedDir>,
    pub(super) loop_device: Option<Rc<LoopDevice>>,

    pub component_definition: Component,
    pub transfers: Vec<Transfer>,
    pub disabled_transfers: Vec<Transfer>,
    pub features: Features,

    /// The newest first, once all are known.
    pub update_sets: Vec<UpdateSet>,
    // Positions in the list.
    pub newest_installed: Option<usize>,
    pub candidate: Option<usize>,

    pub web_cache: WebCache,

    /// See sysupdate_cleanup.rs.
    pub installdb_fd: Option<OwnedFd>,
}

impl Default for Context {
    /// `CONTEXT_NULL`
    fn default() -> Self {
        Self {
            definitions: None,
            sync: true,
            instances_max: u64::MAX,
            root: None,
            image: None,
            reboot: false,
            cleanup: None,
            component: None,
            component_select: SelectMode::Explicit,
            feature_select: SelectMode::Explicit,
            verify: None,
            image_policy: None,
            offline: true,
            transfer_source: None,
            mounted_dir: None,
            loop_device: None,
            component_definition: Component {
                description: None,
                documentation: Vec::new(),
                enabled: true,
                suggest: None,
                suggest_on: Vec::new(),
            },
            transfers: Vec::new(),
            disabled_transfers: Vec::new(),
            features: Features::new(),
            update_sets: Vec::new(),
            newest_installed: None,
            candidate: None,
            web_cache: WebCache::default(),
            installdb_fd: None,
        }
    }
}

/// The same options for another component. A mounted image stays with the base, which has to exist longer therefore.
pub fn context_from_base_with_component(base: &Context, component: &str) -> Context {
    Context {
        instances_max: base.instances_max,
        sync: base.sync,
        reboot: base.reboot,
        verify: base.verify,
        offline: base.offline,
        cleanup: base.cleanup,
        feature_select: base.feature_select,
        root: base.root.clone(),
        image: base.image.clone(),
        transfer_source: base.transfer_source.clone(),
        image_policy: base.image_policy.clone(),
        component: Some(component.to_string()),
        ..Context::default()
    }
}

fn list_definitions(c: &Context, dirs: &[&str], suffix: &str) -> Result<Vec<ConfFile>> {
    let flags = ConfFilesFlags::REGULAR
        | ConfFilesFlags::FILTER_MASKED
        | ConfFilesFlags::WARN
        | ConfFilesFlags::DONT_PREFIX_ROOT;
    conf_files_list_strv_full(Some(suffix), c.root.as_deref(), flags, dirs)
        .map_err(|e| log_error_errno!(e, "Failed to enumerate sysupdate.d/*{suffix} definitions"))
}

fn read_features(c: &mut Context, dirs: &[&str]) -> Result {
    for e in list_definitions(c, dirs, ".feature")? {
        let f = feature_read_definition(c.root.as_deref(), &e.result, dirs)?;
        c.features.insert(f.id.clone(), f);
    }
    Ok(())
}

fn read_transfers(c: &mut Context, dirs: &[&str], suffix: &str, node: Option<&str>) -> Result {
    let (mut transfers, mut disabled) = (Vec::new(), Vec::new());
    let (root, transfer_source) = (c.root.as_deref(), c.transfer_source.as_deref());
    for e in list_definitions(c, dirs, suffix)? {
        let mut t = Transfer::new();
        transfer_read_definition(&mut t, root, transfer_source, &e.result, dirs, &c.features)?;
        transfer_resolve_paths(&mut t, root, transfer_source, node)?;
        if t.enabled {
            transfers.push(t);
        } else {
            disabled.push(t);
        }
    }
    c.transfers = transfers;
    c.disabled_transfers = disabled;
    Ok(())
}

fn suggest_on(
    c: &ParseContext<'_>,
    d: &mut Definition<'_, Component>,
    t: ConditionType,
) -> Result<bool> {
    config_parse_condition(c, &mut d.object.suggest_on, d.root, t)
}

sd_basic::config_items! {
    fn component_lookup<'a>(d: &mut Definition<'a, Component>) {
        "Component.Description": config_parse_string => d.object.description;
        "Component.Documentation": |c, d| config_parse_url_specifiers_many(c, &mut d.object.documentation, d.root);
        "Component.Enabled": config_parse_bool => d.object.enabled;
        "Component.Suggest": config_parse_tristate => d.object.suggest;
        "Component.SuggestOnArchitecture": |c, d| suggest_on(c, d, ConditionType::Architecture);
        "Component.SuggestOnFirmware": |c, d| suggest_on(c, d, ConditionType::Firmware);
        "Component.SuggestOnVirtualization": |c, d| suggest_on(c, d, ConditionType::Virtualization);
        "Component.SuggestOnHost": |c, d| suggest_on(c, d, ConditionType::Host);
        "Component.SuggestOnFraction": |c, d| suggest_on(c, d, ConditionType::Fraction);
        "Component.SuggestOnKernelCommandLine": |c, d| suggest_on(c, d, ConditionType::KernelCommandLine);
        "Component.SuggestOnVersion": |c, d| suggest_on(c, d, ConditionType::Version);
        "Component.SuggestOnCredential": |c, d| suggest_on(c, d, ConditionType::Credential);
        "Component.SuggestOnSecurity": |c, d| suggest_on(c, d, ConditionType::Security);
        "Component.SuggestOnOSRelease": |c, d| suggest_on(c, d, ConditionType::OsRelease);
        "Component.SuggestOnMachineTag": |c, d| suggest_on(c, d, ConditionType::MachineTag);
    }
}

fn read_component(c: &mut Context) -> Result {
    let Some(component) = c.component.as_ref().filter(|_| c.definitions.is_none()) else {
        return Ok(());
    };
    let root = c.root.as_deref();
    config_parse_standard_file_with_dropins_full(
        root,
        None,
        &format!("sysupdate.{component}.component"),
        Some(&["Component"]),
        &config_item_perf_lookup(component_lookup),
        ConfigParseFlags::WARN,
        &mut Definition {
            object: &mut c.component_definition,
            root,
        },
    )
    .map(drop)
}

bitflags::bitflags! {
    /// What is an error if it is missing.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct ReadDefinitionsFlags: u32 {
        const REQUIRES_ENABLED_TRANSFERS = 1 << 0;
        const REQUIRES_ANY_TRANSFERS = 1 << 1;
        const REQUIRES_ENABLED_COMPONENT = 1 << 2;
    }
}

fn context_read_definitions(
    c: &mut Context,
    node: Option<&str>,
    flags: ReadDefinitionsFlags,
) -> Result {
    let dirs = match (&c.definitions, &c.component) {
        (Some(definitions), _) => vec![definitions.clone()],
        (None, Some(component)) => conf_paths(&format!("sysupdate.{component}.d")),
        (None, None) => conf_paths("sysupdate.d"),
    };
    let dirs: Vec<&str> = dirs.iter().map(String::as_str).collect();

    read_component(c)?;
    read_features(c, &dirs)?;
    read_transfers(c, &dirs, ".transfer", node)?;
    let found = |c: &Context| !c.transfers.is_empty() || !c.disabled_transfers.is_empty();
    if !found(c) {
        read_transfers(c, &dirs, ".conf", node)?;
        if found(c) {
            log_warning!("As of v257, transfer definitions should have the '.transfer' extension.");
        }
    }

    let enough = if flags.contains(ReadDefinitionsFlags::REQUIRES_ENABLED_TRANSFERS) {
        !c.transfers.is_empty()
    } else {
        found(c)
    };
    if flags.contains(ReadDefinitionsFlags::REQUIRES_ANY_TRANSFERS) && !enough {
        match &c.component {
            Some(component) => {
                log_error!("No transfer definitions for component '{component}' found.");
            }
            None => log_error!("No transfer definitions found."),
        }
        return Err(Errno::ENOENT);
    }
    if flags.contains(ReadDefinitionsFlags::REQUIRES_ENABLED_COMPONENT)
        && !c.component_definition.enabled
    {
        return Err(log_error_synthetic!(
            Errno::EHOSTDOWN,
            "Component is disabled."
        ));
    }
    Ok(())
}

fn context_load_installed_instances(c: &mut Context) -> Result {
    log_debug!("Discovering installed instances{}", glyph(Glyph::Ellipsis));
    for t in c.transfers.iter_mut().chain(&mut c.disabled_transfers) {
        let verify = c.verify.unwrap_or(t.verify);
        resource_load_instances(&mut t.target, verify, Some(&mut c.web_cache))?;
    }
    Ok(())
}

fn context_load_available_instances(c: &mut Context) -> Result {
    log_info!("Discovering available instances{}", glyph(Glyph::Ellipsis));
    for t in &mut c.transfers {
        let verify = c.verify.unwrap_or(t.verify);
        resource_load_instances(&mut t.source, verify, Some(&mut c.web_cache))?;
    }
    Ok(())
}

/// Mounts the image, if one was specified and it is not mounted yet.
fn context_process_image(c: &mut Context, read_only: bool) -> Result {
    let Some(image) = c.image.as_ref().filter(|_| c.root.is_none()) else {
        return Ok(());
    };
    let mut flags = DissectImageFlags::FSCK
        | DissectImageFlags::MKDIR
        | DissectImageFlags::GROWFS
        | DissectImageFlags::RELAX_VAR_CHECK
        | DissectImageFlags::USR_NO_ROOT
        | DissectImageFlags::GENERIC_ROOT
        | DissectImageFlags::REQUIRE_ROOT
        | DissectImageFlags::ALLOW_USERSPACE_VERITY;
    if read_only {
        flags |= DissectImageFlags::READ_ONLY;
    }
    let (mounted_dir, _, loop_device) =
        mount_image_privately_interactively(image, c.image_policy.as_ref(), flags)?;
    c.root = Some(mounted_dir.clone());
    c.mounted_dir = Some(MountedDir(mounted_dir));
    c.loop_device = Some(loop_device);
    Ok(())
}

/// Loads all there is to know without asking the source, i.e. the Internet, for the versions it has.
pub fn context_load_offline(
    c: &mut Context,
    image_read_only: bool,
    flags: ReadDefinitionsFlags,
) -> Result {
    context_process_image(c, image_read_only)?;
    let node = c.loop_device.as_ref().map(|d| d.node.clone());
    context_read_definitions(c, node.as_deref(), flags)?;
    context_load_installed_instances(c)
}

/// The same with the versions of the source, as long as `--offline` was not specified.
pub fn context_load_online(
    c: &mut Context,
    image_read_only: bool,
    flags: ReadDefinitionsFlags,
) -> Result {
    context_load_offline(c, image_read_only, flags)?;
    if !c.offline {
        context_load_available_instances(c)?;
    }
    context_discover_update_sets(c)
}

pub fn context_list_components(c: &Context) -> Result<Vec<String>> {
    get_component_list(c.root.as_deref())
}

/// Whether there is at least one transfer in sysupdate.d, i.e. an installation that is not a component.
pub fn context_has_default_component(c: &Context) -> bool {
    c.definitions.is_none()
        && c.component.is_none()
        && (!c.transfers.is_empty() || !c.disabled_transfers.is_empty())
}

pub fn context_component_is_suggested(c: &Context) -> Result<bool> {
    // The main system is not.
    if c.component.is_none() {
        return Err(Errno::ENOTTY);
    }
    is_suggested(
        c.component_definition.suggest,
        &c.component_definition.suggest_on,
    )
}
