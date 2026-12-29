//! systemd-sysext and systemd-confext: `src/sysext/sysext.c`

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libcryptsetup.so.12", "libselinux.so.1";
    suggested: "libcrypto.so.4";
}

mod context;
mod merge;

use std::ffi::OsString;
use std::process::ExitCode;

use nix::sys::stat::stat;
use sd_basic::argv_util::invoked_by_systemd;
use sd_basic::capability_util::{CAP_SYS_ADMIN, have_effective_cap};
use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::image_policy::parse_image_policy_argument;
use sd_basic::initrd_util::in_initrd;
use sd_basic::os_util::ImageClass;
use sd_basic::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_get_bool};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::string_util::one_zero;
use sd_basic::time::{NSEC_PER_USEC, USEC_PER_SEC, Usec};
use sd_basic::{
    Errno, Result, log_debug_errno, log_debug_errno_field, log_error_errno, log_error_errno_field,
    log_info, log_notice,
};
use sd_daemon_shared::bus_polkit::varlink_verify_polkit_async;
use sd_daemon_shared::varlink_event::varlink_server_loop_auto;
use sd_daemon_shared::{Daemon, VarlinkLink, VarlinkServer, application};
use sd_machine_shared::discover_image::{image_discover, image_read_metadata, image_to_json};
use sd_shared::format_table::{Cell, CellData, Table, TableErsatz};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    HELP, INTROSPECT_CLI, JSON, NO_LEGEND, NO_PAGER, Opt, VERSION, option_long,
};
use sd_shared::pager::PagerFlags;
use sd_shared::parse_argument::{parse_boolean_argument, parse_json_argument, parse_path_argument};
use sd_shared::verbs::{
    Cli, CommandDescription, CommandFlags, VERB_ANY, VerbFlags, command, invoked_as, verb,
    verb_default_noarg, verb_noarg,
};
use sd_varlink::interfaces::varlink_io_systemd_sys_update_notify::VL_INTERFACE_IO_SYSTEMD_SYS_UPDATE_NOTIFY;
use sd_varlink::interfaces::varlink_io_systemd_sysext::VL_INTERFACE_IO_SYSTEMD_SYSEXT;
use sd_varlink::json::{self, Builder, DispatchField, Value, VariantType};
use sd_varlink::varlink_util::{varlink_check_privileged_peer, varlink_server_new};
use sd_varlink::{InvocationFlags, MethodFlags, ServerFlags, dispatch_table};

use context::{
    Args, Context, MutableMode, context_from_cmdline, image_class_info, parse_mutable_mode,
};
use merge::{Images, is_our_mount_point, merge, read_extensions_file, unmerge};

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long("root", "PATH", "Operate relative to root PATH"),
    option_long(
        "mutable",
        "MODE",
        "Specify a mutability mode (yes, no, auto, import, ephemeral, ephemeral-import, help)",
    ),
    option_long(
        "image-policy",
        "POLICY",
        "Specify disk image dissection policy",
    ),
    option_long(
        "noexec",
        "BOOL",
        "Whether to mount extension overlay with noexec",
    ),
    option_long("force", "", "Ignore version incompatibilities"),
    option_long("no-reload", "", "Do not reload the service manager"),
    option_long(
        "always-refresh",
        "BOOL",
        "Whether to refresh when no changes were found",
    ),
    NO_PAGER,
    NO_LEGEND,
    JSON,
    INTROSPECT_CLI,
];

static CLI: Cli<Args> = Cli {
    items: &[
        command(CommandDescription {
            names: &["systemd-sysext"],
            abstract_: "Merge system extension images into /usr/ and /opt/.",
            man_pages: &["systemd-sysext(8)"],
            flags: CommandFlags::VERBS_SHARED,
            ..CommandDescription::EMPTY
        }),
        command(CommandDescription {
            names: &["systemd-confext"],
            abstract_: "Merge configuration extension images into /etc/.",
            man_pages: &["systemd-confext(8)"],
            flags: CommandFlags::VERBS_SHARED,
            ..CommandDescription::EMPTY
        }),
        verb_default_noarg(verb_status, "status", "Show current merge status (default)"),
        verb_noarg(
            verb_merge,
            "merge",
            "Merge extensions into relevant hierarchies",
        ),
        verb_noarg(
            verb_unmerge,
            "unmerge",
            "Unmerge extensions from relevant hierarchies",
        ),
        verb_noarg(verb_refresh, "refresh", "Unmerge/merge extensions again"),
        verb_noarg(verb_list, "list", "List installed extensions"),
        verb(
            verb_help,
            "help",
            &[],
            VERB_ANY,
            VERB_ANY,
            VerbFlags::empty(),
            "",
        ),
    ],
    options: OPTIONS,
};

fn stat_mtime(p: &str) -> Result<Usec> {
    let st = stat(p)?;
    Ok(st.st_mtime as u64 * USEC_PER_SEC + st.st_mtime_nsec as u64 / NSEC_PER_USEC)
}

fn verb_status(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let c = context_from_cmdline(args, args.image_class)?;
    let mut t = Table::new(&["hierarchy", "extensions", "since"]);
    t.set_ersatz_string(TableErsatz::Dash);

    let mut ret = Ok(0);
    for p in &c.hierarchies {
        let resolved = match chase(p, c.root.as_deref(), ChaseFlags::PREFIX_ROOT) {
            Ok(r) => r.path,
            Err(Errno::ENOENT) => {
                log_debug_errno_field!(
                    Errno::ENOENT,
                    "Hierarchy '{}{p}' does not exist, ignoring.",
                    c.root_prefix()
                );
                continue;
            }
            Err(e) => {
                ret = ret.and(Err(log_error_errno!(
                    e,
                    "Failed to resolve path to hierarchy '{}{p}'",
                    c.root_prefix()
                )));
                continue;
            }
        };
        match is_our_mount_point(c.image_class, &resolved) {
            Ok(true) => {}
            Ok(false) => {
                t.add_many([
                    Cell::path(p.as_str()),
                    Cell::strv::<String>([]),
                    Cell::empty(),
                ]);
                continue;
            }
            Err(e) => {
                ret = ret.and(Err(e));
                continue;
            }
        }
        let l = read_extensions_file(c.image_class, &resolved)?;
        let mtime = stat_mtime(p).map_err(|e| log_error_errno!(e, "Failed to stat() '{p}'"))?;
        t.add_many([
            Cell::path(p.as_str()),
            Cell::strv(l),
            Cell::new(CellData::Timestamp(mtime)),
        ]);
    }
    t.set_sort(&[0]);
    t.print_with_pager(args.json_format_flags, args.pager_flags, args.legend)?;
    ret
}

fn image_discover_and_read_metadata(c: &Context) -> Result<Images> {
    let root = c.root.as_deref();
    let mut images = image_discover(Some(RuntimeScope::System), c.image_class, root)
        .map_err(|e| log_error_errno!(e, "Failed to discover images"))?;
    let policy = &c.info().default_image_policy;
    for img in images.values_mut() {
        image_read_metadata(img, root, Some(policy), RuntimeScope::System)
            .map_err(|e| log_error_errno!(e, "Failed to read metadata for image {}", img.name))?;
    }
    Ok(images)
}

/// The first hierarchy that is merged already.
fn look_for_merged_hierarchies(c: &Context) -> Result<Option<&str>> {
    for p in &c.hierarchies {
        let resolved = match chase(p, c.root.as_deref(), ChaseFlags::PREFIX_ROOT) {
            Ok(r) => r.path,
            Err(Errno::ENOENT) => {
                log_debug_errno_field!(
                    Errno::ENOENT,
                    "Hierarchy '{}{p}' does not exist, ignoring.",
                    c.root_prefix()
                );
                continue;
            }
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to resolve path to hierarchy '{}{p}'",
                    c.root_prefix()
                ));
            }
        };
        if is_our_mount_point(c.image_class, &resolved)? {
            return Ok(Some(p));
        }
    }
    Ok(None)
}

fn check_privileges() -> Result {
    if have_effective_cap(CAP_SYS_ADMIN)
        .map_err(|e| log_error_errno!(e, "Failed to check if we have enough privileges"))?
    {
        return Ok(());
    }
    Err(log_error_synthetic!(Errno::EPERM, "Need to be privileged."))
}

fn verb_merge(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    check_privileges()?;
    let c = context_from_cmdline(args, args.image_class)?;
    let images = image_discover_and_read_metadata(&c)?;
    if let Some(which) = look_for_merged_hierarchies(&c)? {
        return Err(log_error_synthetic!(
            Errno::EBUSY,
            "Hierarchy '{which}' is already merged."
        ));
    }
    merge(&c, &images).map(|_| 0)
}

fn verb_unmerge(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    check_privileges()?;
    unmerge(&context_from_cmdline(args, args.image_class)?).map(|()| 0)
}

/// Afterwards what is merged is what is installed, whatever it was before. If that is the same there is nothing to do.
fn refresh(c: &Context) -> Result {
    let images = image_discover_and_read_metadata(c)?;
    if merge(c, &images)? {
        return Ok(());
    }
    // Without any image the old state is still there.
    unmerge(c)
}

fn verb_refresh(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    check_privileges()?;
    refresh(&context_from_cmdline(args, args.image_class)?).map(|()| 0)
}

fn verb_list(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let images = image_discover(
        Some(RuntimeScope::System),
        args.image_class,
        args.root.as_deref(),
    )
    .map_err(|e| log_error_errno!(e, "Failed to discover images"))?;
    if images.is_empty() && !args.json_format_flags.enabled() {
        log_info!("No OS extensions found.");
        return Ok(0);
    }
    let mut t = Table::new(&["name", "type", "path", "time"]);
    for img in images.values() {
        let time = if img.mtime != 0 {
            img.mtime
        } else {
            img.crtime
        };
        t.add_many([
            Cell::string(img.name.as_str()),
            Cell::string(img.image_type.as_str()),
            Cell::path(img.path.as_str()),
            Cell::new(CellData::Timestamp(time)),
        ]);
    }
    t.set_sort(&[0]);
    t.print_with_pager(args.json_format_flags, args.pager_flags, args.legend)?;
    Ok(0)
}

fn verb_help(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let name = if args.image_class == ImageClass::Confext {
        "systemd-confext"
    } else {
        "systemd-sysext"
    };
    CLI.command_print_help_name(name, Some(args.pager_flags))
}

/// The service: `io.systemd.sysext`
struct Service {
    daemon: Daemon<Self>,
    args: Args,
}

application!(Service, daemon);

/// The class a method is about, by default the one we were called for.
fn image_class_parameter(
    link: &VarlinkLink<Service>,
    value: Option<&str>,
    default: ImageClass,
) -> Result<ImageClass> {
    match value.map(ImageClass::from_string) {
        None => Ok(default),
        Some(Some(c @ (ImageClass::Sysext | ImageClass::Confext))) => Ok(c),
        // It always fails.
        Some(_) => link.error_invalid_parameter_name("class").map(|()| default),
    }
}

#[derive(Default)]
struct MethodMergeParameters {
    class: Option<String>,
    force: Option<bool>,
    no_reload: Option<bool>,
    always_refresh: Option<bool>,
    noexec: Option<bool>,
}

/// The settings for a merge, `None` as long as polkit has not allowed it.
fn acquire_merge_context(
    s: &mut Service,
    link: &VarlinkLink<Service>,
    parameters: &Value,
    verb: &str,
) -> Result<Option<Context>> {
    const TABLE: &[DispatchField<MethodMergeParameters>] = dispatch_table! { MethodMergeParameters;
        "class", VariantType::String, json::dispatch_string, class, 0;
        "force", VariantType::Boolean, json::dispatch_tristate, force, 0;
        "noReload", VariantType::Boolean, json::dispatch_tristate, no_reload, 0;
        "alwaysRefresh", VariantType::Boolean, json::dispatch_tristate, always_refresh, 0;
        "noexec", VariantType::Boolean, json::dispatch_tristate, noexec, 0;
        "allowInteractiveAuthentication", VariantType::Boolean;
    };
    let mut p = MethodMergeParameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;
    let class = image_class_parameter(link, p.class.as_deref(), s.args.image_class)?;

    let mut c = context_from_cmdline(&s.args, class)?;
    c.force = p.force.unwrap_or(c.force);
    c.no_reload = p.no_reload.unwrap_or(c.no_reload);
    c.always_refresh = p.always_refresh.unwrap_or(c.always_refresh);
    c.noexec = p.noexec.or(c.noexec);

    let details = [
        ("verb", verb),
        ("force", one_zero(c.force)),
        ("noReload", one_zero(c.no_reload)),
        ("noexec", one_zero(c.noexec == Some(true))),
    ];
    let action = c.info().polkit_rw_action_id;
    Ok(varlink_verify_polkit_async(s, link, None, action, &details)?.then_some(c))
}

fn vl_method_merge(
    s: &mut Service,
    link: &VarlinkLink<Service>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let Some(c) = acquire_merge_context(s, link, parameters, "merge")? else {
        return Ok(());
    };
    let images = image_discover_and_read_metadata(&c)?;
    if let Some(which) = look_for_merged_hierarchies(&c)? {
        return link.error(
            "io.systemd.sysext.AlreadyMerged",
            Builder::new().string("hierarchy", which),
        );
    }
    merge(&c, &images)?;
    link.reply(Value::NULL)
}

#[derive(Default)]
struct MethodUnmergeParameters {
    class: Option<String>,
    no_reload: Option<bool>,
}

fn vl_method_unmerge(
    s: &mut Service,
    link: &VarlinkLink<Service>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    const TABLE: &[DispatchField<MethodUnmergeParameters>] = dispatch_table! { MethodUnmergeParameters;
        "class", VariantType::String, json::dispatch_string, class, 0;
        "noReload", VariantType::Boolean, json::dispatch_tristate, no_reload, 0;
        "allowInteractiveAuthentication", VariantType::Boolean;
    };
    let mut p = MethodUnmergeParameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;
    let class = image_class_parameter(link, p.class.as_deref(), s.args.image_class)?;

    let mut c = context_from_cmdline(&s.args, class)?;
    c.no_reload = p.no_reload.unwrap_or(c.no_reload);

    let details = [("verb", "unmerge"), ("noReload", one_zero(c.no_reload))];
    let action = c.info().polkit_rw_action_id;
    if !varlink_verify_polkit_async(s, link, None, action, &details)? {
        return Ok(());
    }
    unmerge(&c)?;
    link.reply(Value::NULL)
}

fn vl_method_refresh(
    s: &mut Service,
    link: &VarlinkLink<Service>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let Some(c) = acquire_merge_context(s, link, parameters, "refresh")? else {
        return Ok(());
    };
    refresh(&c)?;
    link.reply(Value::NULL)
}

/// systemd-sysupdate has installed something. It only tells systemd-sysext, but that can have been either kind of
/// extension. The parameters do not matter.
fn vl_method_on_completed_update(
    s: &mut Service,
    link: &VarlinkLink<Service>,
    _: &Value,
    _: MethodFlags,
) -> Result {
    varlink_check_privileged_peer(link)?;
    // In the order of the boot, and one goes on if the other fails.
    let mut r = Ok(());
    for class in [ImageClass::Confext, ImageClass::Sysext] {
        r = r.and(context_from_cmdline(&s.args, class).and_then(|c| refresh(&c)));
    }
    r?;
    link.reply(Value::NULL)
}

fn vl_method_list(
    s: &mut Service,
    link: &VarlinkLink<Service>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    struct Parameters {
        class: Option<String>,
    }
    const TABLE: &[DispatchField<Parameters>] = dispatch_table! { Parameters;
        "class", VariantType::String, json::dispatch_string, class, 0;
        "allowInteractiveAuthentication", VariantType::Boolean;
    };
    let mut p = Parameters { class: None };
    link.dispatch(parameters, TABLE, &mut p)?;
    let class = image_class_parameter(link, p.class.as_deref(), s.args.image_class)?;

    let action = image_class_info(class).polkit_ro_action_id;
    if !varlink_verify_polkit_async(s, link, None, action, &[("verb", "list")])? {
        return Ok(());
    }
    let images = image_discover(Some(RuntimeScope::System), class, s.args.root.as_deref())?;
    link.set_sentinel(Some("io.systemd.sysext.NoImagesFound"))?;
    for img in images.values() {
        link.reply(image_to_json(img))?;
    }
    Ok(())
}

/// Returns what is left of the command line, or `None` if there is nothing more to do.
fn parse_argv(argv: Vec<OsString>, args: &mut Args) -> Result<Option<Vec<String>>> {
    let mut opts = CLI.option_parser(argv);
    while let Some(option) = opts.option_parse()? {
        let arg = opts.optional_arg().unwrap_or_default();
        match option {
            "help" => return verb_help(&[], 0, args).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "root" => {
                args.root = parse_path_argument(arg, false)?;
                args.no_reload = true;
            }
            "mutable" => {
                if arg == "help" {
                    if args.legend {
                        println!("Known mutability modes:");
                    }
                    for m in MutableMode::ALL {
                        println!("{m}");
                    }
                    return Ok(None);
                }
                args.mutable = Some(parse_mutable_mode(arg).map_err(|e| {
                    log_error_errno_field!(e, "Failed to parse argument to --mutable=: {arg}")
                })?);
            }
            "image-policy" => args.image_policy = Some(parse_image_policy_argument(arg)?),
            "noexec" => args.noexec = Some(parse_boolean_argument("--noexec", Some(arg))?),
            "force" => args.force = true,
            "no-reload" => args.no_reload = true,
            "always-refresh" => {
                args.always_refresh = parse_boolean_argument("--always-refresh", Some(arg))?;
            }
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "no-legend" => args.legend = false,
            "json" => match parse_json_argument(arg)? {
                Some(flags) => args.json_format_flags = flags,
                None => return Ok(None),
            },
            "introspect-cli" => return CLI.introspect_cli(args.json_format_flags).map(|_| None),
            // Every option of the table has an arm.
            _ => return Err(Errno::EINVAL),
        }
    }
    args.varlink = sd_varlink::invocation(InvocationFlags::ALLOW_ACCEPT)
        .map_err(|e| log_error_errno!(e, "Failed to check if invoked in Varlink mode"))?;
    Ok(Some(opts.args()))
}

fn vl_server(args: Args) -> Result<i32> {
    let daemon =
        Daemon::new().map_err(|e| log_error_errno!(e, "Failed to allocate Varlink server"))?;
    let mut s = Service { daemon, args };
    let server: VarlinkServer<Service> =
        varlink_server_new(ServerFlags::ACCOUNT_UID | ServerFlags::INHERIT_USERDATA);
    server
        .add_interface_many(&[
            &VL_INTERFACE_IO_SYSTEMD_SYSEXT,
            &VL_INTERFACE_IO_SYSTEMD_SYS_UPDATE_NOTIFY,
        ])
        .map_err(|e| log_error_errno!(e, "Failed to add Varlink interfaces"))?;
    server
        .bind_method_many(&[
            ("io.systemd.sysext.Merge", vl_method_merge),
            ("io.systemd.sysext.Unmerge", vl_method_unmerge),
            ("io.systemd.sysext.Refresh", vl_method_refresh),
            ("io.systemd.sysext.List", vl_method_list),
            (
                "io.systemd.SysUpdate.Notify.OnCompletedUpdate",
                vl_method_on_completed_update,
            ),
        ])
        .map_err(|e| log_error_errno!(e, "Failed to bind Varlink methods"))?;
    varlink_server_loop_auto(&mut s, server).map_err(|e| match e {
        Errno::EPERM => {
            log_error_errno_field!(e, "Invoked by unprivileged Varlink peer, refusing.");
            e
        }
        e => log_error_errno!(e, "Failed to run Varlink event loop"),
    })?;
    Ok(0)
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let mut args = Args::default();
    if invoked_as().contains("systemd-confext") {
        args.image_class = ImageClass::Confext;
    }
    let Some(verb_args) = parse_argv(argv, &mut args)? else {
        return Ok(0);
    };

    // In the initrd both variants of the option can be there, and mean different things.
    let rd = if in_initrd() && args.root.is_none() {
        "rd."
    } else {
        ""
    };
    let cmdline_opt = format!("{rd}systemd.{}", args.image_class);
    match proc_cmdline_get_bool(&cmdline_opt, ProcCmdlineFlags::TRUE_WHEN_MISSING) {
        Ok(Some(false)) if invoked_by_systemd() => {
            log_notice!(
                "Disabled by the kernel command line option '{cmdline_opt}=', skipping execution."
            );
            return Ok(0);
        }
        Ok(_) => {}
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to check '{cmdline_opt}=' kernel command line option, proceeding"
            );
        }
    }

    if args.varlink {
        return vl_server(args);
    }
    CLI.dispatch_verb(&verb_args, &mut args)
}

fn main() -> ExitCode {
    main_function(run)
}
