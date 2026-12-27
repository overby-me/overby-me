//! The part of `src/sysext/sysext.c` about settings: what is different between system and configuration extensions, and
//! what the command line, the environment and the configuration file say.

use nix::mount::MsFlags;
use sd_basic::conf_parser::{
    ConfigParseFlags, ConfigTableItem, ParseContext, config_item_table_lookup, config_parse_enum,
    config_parse_standard_file_with_dropins_full,
};
use sd_basic::env_util::secure_getenv;
use sd_basic::image_policy::{
    IMAGE_POLICY_CONFEXT, IMAGE_POLICY_SYSEXT, ImagePolicy, config_parse_image_policy,
};
use sd_basic::os_util::ImageClass;
use sd_basic::parse_util::parse_boolean;
use sd_basic::{Result, log_error_errno, log_warning, log_warning_errno, string_table};
use sd_dissect::extension_util::parse_env_extension_hierarchies;
use sd_shared::pager::PagerFlags;
use sd_varlink::json::FormatFlags;

string_table! {
    pub enum MutableMode {
        No = "no",
        Yes = "yes",
        /// If there is a directory for it
        Auto = "auto",
        /// Read-only, but with what is in that directory
        Import = "import",
        Ephemeral = "ephemeral",
        EphemeralImport = "ephemeral-import",
    }
}

impl MutableMode {
    pub fn is_ephemeral(self) -> bool {
        matches!(self, Self::Ephemeral | Self::EphemeralImport)
    }
}

/// A boolean is fine as well.
pub fn parse_mutable_mode(p: &str) -> Result<MutableMode> {
    if let Some(m) = MutableMode::from_string(p) {
        return Ok(m);
    }
    Ok(if parse_boolean(p)? {
        MutableMode::Yes
    } else {
        MutableMode::No
    })
}

pub struct ImageClassInfo {
    pub short_identifier: &'static str,
    pub short_identifier_plural: &'static str,
    pub polkit_rw_action_id: &'static str,
    pub polkit_ro_action_id: &'static str,
    /// In a merged hierarchy, for what we want to know about it later
    pub dot_directory_name: &'static str,
    pub level_env: &'static str,
    name_env: &'static str,
    mode_env: &'static str,
    opts_env: &'static str,
    config_section: &'static str,
    config_file: &'static str,
    pub default_image_policy: ImagePolicy,
    pub default_mount_flags: MsFlags,
}

pub fn image_class_info(class: ImageClass) -> &'static ImageClassInfo {
    static SYSEXT: ImageClassInfo = ImageClassInfo {
        short_identifier: "sysext",
        short_identifier_plural: "extensions",
        polkit_rw_action_id: "io.systemd.sysext.manage",
        polkit_ro_action_id: "io.systemd.sysext.read",
        dot_directory_name: ".systemd-sysext",
        level_env: "SYSEXT_LEVEL",
        name_env: "SYSTEMD_SYSEXT_HIERARCHIES",
        mode_env: "SYSTEMD_SYSEXT_MUTABLE_MODE",
        opts_env: "SYSTEMD_SYSEXT_OVERLAYFS_MOUNT_OPTIONS",
        config_section: "SysExt",
        config_file: "systemd/sysext.conf",
        default_image_policy: IMAGE_POLICY_SYSEXT,
        default_mount_flags: MsFlags::MS_RDONLY.union(MsFlags::MS_NODEV),
    };
    static CONFEXT: ImageClassInfo = ImageClassInfo {
        short_identifier: "confext",
        short_identifier_plural: "confexts",
        polkit_rw_action_id: "io.systemd.confext.manage",
        polkit_ro_action_id: "io.systemd.confext.read",
        dot_directory_name: ".systemd-confext",
        level_env: "CONFEXT_LEVEL",
        name_env: "SYSTEMD_CONFEXT_HIERARCHIES",
        mode_env: "SYSTEMD_CONFEXT_MUTABLE_MODE",
        opts_env: "SYSTEMD_CONFEXT_OVERLAYFS_MOUNT_OPTIONS",
        config_section: "ConfExt",
        config_file: "systemd/confext.conf",
        default_image_policy: IMAGE_POLICY_CONFEXT,
        default_mount_flags: MsFlags::MS_RDONLY
            .union(MsFlags::MS_NODEV)
            .union(MsFlags::MS_NOSUID)
            .union(MsFlags::MS_NOEXEC),
    };
    if class == ImageClass::Confext {
        &CONFEXT
    } else {
        &SYSEXT
    }
}

/// The command line. What is an `Option` was not specified if it is `None`.
#[derive(Clone, Debug)]
pub struct Args {
    pub root: Option<String>,
    pub json_format_flags: FormatFlags,
    pub pager_flags: PagerFlags,
    pub legend: bool,
    pub force: bool,
    pub no_reload: bool,
    pub always_refresh: bool,
    pub noexec: Option<bool>,
    pub image_policy: Option<ImagePolicy>,
    pub varlink: bool,
    pub mutable: Option<MutableMode>,
    /// Confext if that is the name we were called by
    pub image_class: ImageClass,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            root: None,
            json_format_flags: FormatFlags::OFF,
            pager_flags: PagerFlags::empty(),
            legend: true,
            force: false,
            no_reload: false,
            always_refresh: false,
            noexec: None,
            image_policy: None,
            varlink: false,
            mutable: None,
            image_class: ImageClass::Sysext,
        }
    }
}

/// All settings that apply to one class of extensions.
pub struct Context {
    pub image_class: ImageClass,
    pub hierarchies: Vec<String>,
    pub root: Option<String>,
    pub force: bool,
    pub no_reload: bool,
    pub always_refresh: bool,
    pub noexec: Option<bool>,
    pub mutable: MutableMode,
    pub image_policy: Option<ImagePolicy>,
    pub overlayfs_mount_options: Option<String>,
}

impl Context {
    pub fn info(&self) -> &'static ImageClassInfo {
        image_class_info(self.image_class)
    }

    /// For messages about paths below it
    pub fn root_prefix(&self) -> &str {
        self.root.as_deref().unwrap_or_default()
    }
}

struct ConfigFile {
    mutable: MutableMode,
    image_policy: Option<ImagePolicy>,
}

fn config_parse_mutable_mode(c: &ParseContext<'_>, f: &mut ConfigFile) -> Result<bool> {
    config_parse_enum(c, &mut f.mutable, |s| parse_mutable_mode(s).ok())
}

fn config_parse_policy(c: &ParseContext<'_>, f: &mut ConfigFile) -> Result<bool> {
    config_parse_image_policy(c.at(), c.rvalue, &mut f.image_policy).map(|()| true)
}

fn parse_config_file(root: Option<&str>, info: &ImageClassInfo) -> Result<ConfigFile> {
    let mut f = ConfigFile {
        mutable: MutableMode::No,
        image_policy: None,
    };
    let item = |lvalue, parse| ConfigTableItem {
        section: Some(info.config_section),
        lvalue,
        parse,
        ltype: 0,
    };
    config_parse_standard_file_with_dropins_full(
        root,
        None,
        info.config_file,
        Some(&[info.config_section]),
        &config_item_table_lookup(&[
            item("Mutable", config_parse_mutable_mode),
            item("ImagePolicy", config_parse_policy),
        ]),
        ConfigParseFlags::WARN,
        &mut f,
    )?;
    Ok(f)
}

/// The command line comes first, then the environment, and the configuration file last.
pub fn context_from_cmdline(args: &Args, image_class: ImageClass) -> Result<Context> {
    let info = image_class_info(image_class);
    let hierarchies = parse_env_extension_hierarchies(info.name_env).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to determine {} hierarchies",
            info.short_identifier
        )
    })?;

    let mut mutable = None;
    if let Some(v) = secure_getenv(info.mode_env) {
        match parse_mutable_mode(&v) {
            Ok(m) => mutable = Some(m),
            Err(_) => log_warning!(
                "Failed to parse {} environment variable value '{v}'. Ignoring.",
                info.mode_env
            ),
        }
    }
    mutable = args.mutable.or(mutable);
    let mut image_policy = args.image_policy.clone();

    match parse_config_file(args.root.as_deref(), info) {
        Ok(f) => {
            mutable.get_or_insert(f.mutable);
            image_policy = image_policy.or(f.image_policy);
        }
        Err(e) => {
            log_warning_errno!(
                e,
                "Failed to parse {} config file, ignoring",
                info.short_identifier
            );
        }
    }

    Ok(Context {
        image_class,
        hierarchies,
        root: args.root.clone(),
        force: args.force,
        no_reload: args.no_reload,
        always_refresh: args.always_refresh,
        noexec: args.noexec,
        mutable: mutable.unwrap_or(MutableMode::No),
        image_policy,
        overlayfs_mount_options: secure_getenv(info.opts_env),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutability_modes_are_names_or_booleans() {
        assert_eq!(parse_mutable_mode("import"), Ok(MutableMode::Import));
        assert_eq!(
            parse_mutable_mode("ephemeral-import"),
            Ok(MutableMode::EphemeralImport)
        );
        assert_eq!(parse_mutable_mode("on"), Ok(MutableMode::Yes));
        assert_eq!(parse_mutable_mode("0"), Ok(MutableMode::No));
        assert!(parse_mutable_mode("maybe").is_err());
        assert!(parse_mutable_mode("").is_err());
    }
}
