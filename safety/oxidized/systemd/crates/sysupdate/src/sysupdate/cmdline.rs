//! The command line of systemd-sysupdate.

use std::ffi::OsString;
use std::io::Write;

use sd_basic::image_policy::{ImagePolicy, parse_image_policy_argument};
use sd_basic::parse_util::safe_atou64;
use sd_basic::{Errno, Result, log_error, log_error_errno};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::log_setup;
use sd_shared::options::{
    HELP, INTROSPECT_CLI, JSON, NO_LEGEND, NO_PAGER, Opt, VERSION, option, option_long,
};
use sd_shared::pager::PagerFlags;
use sd_shared::parse_argument::{parse_boolean_argument, parse_json_argument, parse_path_argument};
use sd_shared::verbs::{
    Cli, CommandDescription, Item, VERB_ANY, VerbFlags, VerbFunc, command, verb, verb_noarg,
};
use sd_varlink::json::{self, FormatFlags, Value};
use sd_varlink::{InvocationFlags, invocation};

use crate::sysupdate_util::component_name_valid;

use super::components::{verb_components, verb_enable_component};
use super::context::{Context, SelectMode};
use super::features::{verb_enable_feature, verb_features};
use super::show::{verb_check_new, verb_list};
use super::update::{verb_acquire, verb_cleanup, verb_pending_or_reboot, verb_update, verb_vacuum};
use super::varlink::vl_server;

pub struct Arguments {
    pub definitions: Option<String>,
    pub sync: bool,
    /// `u64::MAX` leaves it to the definitions.
    pub instances_max: u64,
    pub json_format_flags: FormatFlags,
    pub pager_flags: PagerFlags,
    pub legend: bool,
    pub root: Option<String>,
    pub image: Option<String>,
    pub reboot: bool,
    pub cleanup: Option<bool>,
    pub feature_select: SelectMode,
    pub component: Option<String>,
    pub component_select: SelectMode,
    pub verify: Option<bool>,
    pub image_policy: Option<ImagePolicy>,
    pub offline: bool,
    pub transfer_source: Option<String>,
}

impl Default for Arguments {
    fn default() -> Self {
        Self {
            definitions: None,
            sync: true,
            instances_max: u64::MAX,
            json_format_flags: FormatFlags::OFF,
            pager_flags: PagerFlags::empty(),
            legend: true,
            root: None,
            image: None,
            reboot: false,
            cleanup: None,
            feature_select: SelectMode::Explicit,
            component: None,
            component_select: SelectMode::Explicit,
            verify: None,
            image_policy: None,
            offline: false,
            transfer_source: None,
        }
    }
}

pub fn context_from_cmdline(args: &Arguments) -> Context {
    Context {
        instances_max: args.instances_max,
        sync: args.sync,
        reboot: args.reboot,
        verify: args.verify,
        offline: args.offline,
        cleanup: args.cleanup,
        component_select: args.component_select,
        feature_select: args.feature_select,
        definitions: args.definitions.clone(),
        root: args.root.clone(),
        image: args.image.clone(),
        component: args.component.clone(),
        transfer_source: args.transfer_source.clone(),
        image_policy: args.image_policy.clone(),
        ..Context::default()
    }
}

/// For the verbs that do not know `--feature-all`, `--component-all` and so on.
pub fn refuse_selection(c: &Context, verb: &str, component_all_supported: bool) -> Result {
    if c.feature_select != SelectMode::Explicit {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--feature-all/--feature-suggested is not supported for '{verb}'."
        ));
    }
    let switches = match c.component_select {
        SelectMode::Explicit => return Ok(()),
        SelectMode::All if component_all_supported => return Ok(()),
        _ if component_all_supported => "--component-suggested",
        _ => "--component-all/--component-suggested",
    };
    Err(log_error_synthetic!(
        Errno::EOPNOTSUPP,
        "{switches} currently not supported for '{verb}'."
    ))
}

/// Refuses `--definitions=` for a verb.
pub fn refuse_definitions(c: &Context, verb: &str) -> Result {
    if c.definitions.is_some() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "The --definitions= switch may not be combined with '{verb}'."
        ));
    }
    Ok(())
}

pub fn dump_json(args: &Arguments, v: &Value) -> Result {
    let mut stdout = std::io::stdout();
    json::dump(Some(v), args.json_format_flags, &mut stdout)
        .map_err(|e| log_error_errno!(e, "Failed to print JSON"))?;
    let _ = stdout.flush();
    Ok(())
}

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option("C", "component", "NAME", "Select component to update"),
    option("A", "component-all", "", "Select all components"),
    option(
        "S",
        "component-suggested",
        "",
        "Select all suggested components",
    ),
    option("a", "feature-all", "", "Select all features"),
    option(
        "s",
        "feature-suggested",
        "",
        "Select all suggested features",
    ),
    option_long(
        "definitions",
        "DIR",
        "Find transfer definitions in specified directory",
    ),
    option_long("root", "PATH", "Operate on an alternate filesystem root"),
    option_long("image", "PATH", "Operate on disk image as filesystem root"),
    option_long(
        "image-policy",
        "POLICY",
        "Specify disk image dissection policy",
    ),
    option_long(
        "transfer-source",
        "PATH",
        "Specify the directory to transfer sources from",
    ),
    option(
        "m",
        "instances-max",
        "INT",
        "How many instances to maintain",
    ),
    option_long("sync", "BOOL", "Controls whether to sync data to disk"),
    option_long("verify", "BOOL", "Force signature verification on or off"),
    option_long("reboot", "", "Reboot after updating to newer version"),
    option_long("offline", "", "Do not fetch metadata from the network"),
    option_long(
        "cleanup",
        "BOOL",
        "Clean up orphaned files after completing update",
    ),
    NO_PAGER,
    NO_LEGEND,
    JSON,
    INTROSPECT_CLI,
];

type Dispatch = VerbFunc<Arguments>;

/// Takes one argument at most.
const fn verb_optional(
    dispatch: Dispatch,
    name: &'static str,
    argspec: &'static [&'static str],
    flags: VerbFlags,
    help: &'static str,
) -> Item<Arguments> {
    verb(dispatch, name, argspec, VERB_ANY, 2, flags, help)
}

/// The arguments may be replaced by an option, so the verb itself checks whether there are any.
const fn verb_many(
    dispatch: Dispatch,
    name: &'static str,
    argspec: &'static [&'static str],
    help: &'static str,
) -> Item<Arguments> {
    verb(
        dispatch,
        name,
        argspec,
        1,
        VERB_ANY,
        VerbFlags::empty(),
        help,
    )
}

const fn verb_exact(dispatch: Dispatch, name: &'static str, help: &'static str) -> Item<Arguments> {
    verb(dispatch, name, &[], 1, 1, VerbFlags::empty(), help)
}

fn verb_help(_: &[String], _: usize, args: &mut Arguments) -> Result<i32> {
    CLI.command_print_help(Some(args.pager_flags))
}

const NO_FLAGS: VerbFlags = VerbFlags::empty();

static CLI: Cli<Arguments> = Cli {
    items: &[
        command(CommandDescription {
            names: &["systemd-sysupdate"],
            abstract_: "Update OS images.",
            man_pages: &["systemd-sysupdate(8)"],
            ..CommandDescription::EMPTY
        }),
        verb_optional(
            verb_list,
            "list",
            &["[VERSION]"],
            VerbFlags::DEFAULT,
            "Show installed and available versions",
        ),
        verb_optional(
            verb_features,
            "features",
            &["[FEATURE]"],
            NO_FLAGS,
            "Show optional features",
        ),
        verb_many(
            verb_enable_feature,
            "enable-feature",
            &["FEATURE…"],
            "Enable optional feature",
        ),
        verb_many(
            verb_enable_feature,
            "disable-feature",
            &["FEATURE…"],
            "Disable optional feature",
        ),
        verb_noarg(
            verb_check_new,
            "check-new",
            "Check if there's a new version available",
        ),
        verb_optional(
            verb_update,
            "update",
            &["[VERSION]"],
            NO_FLAGS,
            "Install new version now",
        ),
        verb_optional(
            verb_acquire,
            "acquire",
            &["[VERSION]"],
            NO_FLAGS,
            "Acquire (download) new version now",
        ),
        verb_noarg(verb_vacuum, "vacuum", "Make room, by deleting old versions"),
        verb_noarg(verb_cleanup, "cleanup", "Clean up orphaned files"),
        verb_exact(
            verb_pending_or_reboot,
            "pending",
            "Report whether a newer version is installed than currently booted",
        ),
        verb_exact(
            verb_pending_or_reboot,
            "reboot",
            "Reboot if a newer version is installed than booted",
        ),
        verb_noarg(verb_components, "components", "Show list of components"),
        verb_many(
            verb_enable_component,
            "enable-component",
            &["COMPONENT…"],
            "Enable component",
        ),
        verb_many(
            verb_enable_component,
            "disable-component",
            &["COMPONENT…"],
            "Disable component",
        ),
        verb(verb_help, "help", &[], VERB_ANY, VERB_ANY, NO_FLAGS, ""),
    ],
    options: OPTIONS,
};

/// Returns the verb and its arguments, or `None` if there is nothing more to do.
fn parse_argv(argv: Vec<OsString>, args: &mut Arguments) -> Result<Option<Vec<String>>> {
    let mut opts = CLI.option_parser(argv);
    while let Some(option) = opts.option_parse()? {
        let arg = opts.optional_arg().unwrap_or_default();
        let boolean = || parse_boolean_argument(&format!("--{option}="), Some(arg));
        match option {
            "help" => return CLI.command_print_help(Some(args.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "component" => {
                if !arg.is_empty() && !component_name_valid(arg) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Component name invalid: {arg}"
                    ));
                }
                args.component = Some(arg.to_string()).filter(|c| !c.is_empty());
                args.component_select = SelectMode::Explicit;
            }
            "component-all" => {
                args.component = None;
                args.component_select = SelectMode::All;
            }
            "component-suggested" => {
                args.component = None;
                args.component_select = SelectMode::Suggested;
            }
            "feature-all" => args.feature_select = SelectMode::All,
            "feature-suggested" => args.feature_select = SelectMode::Suggested,
            "definitions" => args.definitions = parse_path_argument(arg, false)?,
            "root" => args.root = parse_path_argument(arg, false)?,
            "image" => args.image = parse_path_argument(arg, false)?,
            "image-policy" => args.image_policy = Some(parse_image_policy_argument(arg)?),
            "transfer-source" => args.transfer_source = parse_path_argument(arg, false)?,
            "instances-max" => {
                args.instances_max = safe_atou64(arg).inspect_err(|_e| {
                    log_error!("Failed to parse --instances-max= parameter: {arg}");
                })?;
            }
            "sync" => args.sync = boolean()?,
            "verify" => args.verify = Some(boolean()?),
            "reboot" => args.reboot = true,
            "offline" => args.offline = true,
            "cleanup" => args.cleanup = Some(boolean()?),
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "no-legend" => args.legend = false,
            "json" => match parse_json_argument(arg)? {
                Some(flags) => args.json_format_flags = flags,
                None => return Ok(None),
            },
            "introspect-cli" => return CLI.introspect_cli(args.json_format_flags).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!("every option in the table is handled"),
        }
    }
    verify_combination(args)?;
    Ok(Some(opts.args()))
}

fn verify_combination(args: &Arguments) -> Result {
    let refuse = |message: &str| {
        log_error!("{message}");
        Err(Errno::EINVAL)
    };
    if args.image.is_some() && args.root.is_some() {
        return refuse(
            "Please specify either --root= or --image=, the combination of both is not supported.",
        );
    }
    if args.image.is_some() || args.root.is_some() {
        if args.reboot {
            return refuse("The --reboot switch may not be combined with --root= or --image=.");
        }
        if args.definitions.is_some() {
            return refuse(
                "The --definitions= switch may not be combined with --root= or --image=.",
            );
        }
    }
    if args.component.is_some() || args.component_select != SelectMode::Explicit {
        if args.reboot {
            return refuse(
                "The --reboot switch may not be combined with --component=/--component-all/--component-suggested, as automatic reboots only apply to the booted OS version.",
            );
        }
        if args.definitions.is_some() {
            return refuse(
                "The --definitions= and --component=/--component-all/--component-suggested switches may not be combined.",
            );
        }
    }
    Ok(())
}

pub fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let mut args = Arguments::default();
    let Some(verb_args) = parse_argv(argv, &mut args)? else {
        return Ok(0);
    };
    let is_varlink = invocation(InvocationFlags::ALLOW_ACCEPT)
        .map_err(|e| log_error_errno!(e, "Failed to check if invoked in Varlink mode"))?;
    if is_varlink {
        return vl_server().map(|()| 0);
    }
    CLI.dispatch_verb(&verb_args, &mut args)
}
