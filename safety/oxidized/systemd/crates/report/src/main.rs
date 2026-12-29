//! systemd-report: `src/report/report.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    suggested: "libcrypto.so.4";
}

mod report_generate;
mod report_sign;
mod report_upload;

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write;
use std::process::ExitCode;
use std::rc::Rc;

use nix::fcntl::AT_FDCWD;
use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::log::LOG_WARNING;
use sd_basic::path_lookup::runtime_directory_generic;
use sd_basic::recurse_dir::{RecurseDirFlags, readdir_all_at};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::time::{USEC_PER_SEC, Usec, parse_sec};
use sd_basic::web_util::http_header_valid;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_error_errno_field, log_info,
    log_warning, log_warning_errno,
};
use sd_daemon_shared::daemon::{event_loop, set_signal_exit};
use sd_daemon_shared::{AttachedClient, Daemon, application};
use sd_shared::format_table::{Cell, CellData, Table, TableErsatz};
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    HELP, INTROSPECT_CLI, JSON, LOWERCASE_J, NO_LEGEND, NO_PAGER, Opt, VERSION, option_long,
};
use sd_shared::pager::PagerFlags;
use sd_shared::parse_argument::parse_json_argument;
use sd_shared::verbs::{Cli, CommandDescription, VERB_ANY, VerbFlags, command, verb, verb_noarg};
use sd_shared::{log_error_synthetic, log_full_synthetic};
use sd_varlink::interfaces::varlink_io_systemd_report::VL_INTERFACE_IO_SYSTEMD_REPORT;
use sd_varlink::json::{
    self, Builder, DispatchField, DispatchFlags, FormatFlags, Value, VariantType,
};
use sd_varlink::sd_varlink_idl::{
    varlink_idl_field_name_is_valid, varlink_idl_interface_name_is_valid,
};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{
    ERROR_DISCONNECTED, ERROR_METHOD_NOT_FOUND, ERROR_METHOD_NOT_IMPLEMENTED, ERROR_TIMEOUT,
    InvocationFlags, Link, MethodFlags, Reply, ReplyFlags, Server, ServerFlags, Varlink,
};

use report_generate::{context_build_report, context_generate_report};
use report_sign::{
    ReportSignMode, context_sign_report_as_string, dispatch_report_sign_varlink_mode,
};
use report_upload::context_upload_report;

const METRICS_PER_SOURCE_MAX: usize = 16384;
const METRICS_LINKS_MAX: usize = 128;
const TIMEOUT_USEC: Usec = 30 * USEC_PER_SEC;

struct Args {
    pager_flags: PagerFlags,
    legend: bool,
    runtime_scope: RuntimeScope,
    json_format_flags: FormatFlags,
    url: Option<String>,
    key: Option<String>,
    cert: Option<String>,
    trust: Option<String>,
    extra_headers: Vec<String>,
    network_timeout_usec: Usec,
    sign_mode: ReportSignMode,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            pager_flags: PagerFlags::empty(),
            legend: true,
            runtime_scope: RuntimeScope::System,
            json_format_flags: FormatFlags::OFF
                | FormatFlags::PRETTY_AUTO
                | FormatFlags::COLOR_AUTO,
            url: None,
            key: None,
            cert: None,
            trust: None,
            extra_headers: Vec::new(),
            network_timeout_usec: TIMEOUT_USEC,
            sign_mode: ReportSignMode::No,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    ListMetrics,
    DescribeMetrics,
    Generate,
    Upload,
}

const ACTIONS: [Action; 4] = [
    Action::ListMetrics,
    Action::DescribeMetrics,
    Action::Generate,
    Action::Upload,
];

/// A source that has not said yet that there is no more.
struct LinkInfo {
    name: String,
    client: AttachedClient,
    n_metrics: usize,
    logged_metrics_per_source_max_reached: bool,
}

struct Context {
    daemon: Daemon<Self>,
    action: Action,
    link_infos: BTreeMap<usize, LinkInfo>,
    matches: Vec<String>,
    metrics: Vec<Value>,
    n_skipped_metrics: usize,
    n_invalid_metrics: usize,
    n_contacted_sources: usize,
    n_skipped_sources: usize,
}

application!(Context, daemon);

impl Context {
    fn new(action: Action, matches: Vec<String>) -> Result<Self> {
        Ok(Self {
            daemon: Daemon::new()?,
            action,
            link_infos: BTreeMap::new(),
            matches,
            metrics: Vec::new(),
            n_skipped_metrics: 0,
            n_invalid_metrics: 0,
            n_contacted_sources: 0,
            n_skipped_sources: 0,
        })
    }
}

const NO_FLAGS: VerbFlags = VerbFlags::empty();

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    NO_PAGER,
    NO_LEGEND,
    option_long("user", "", "Connect to user service manager"),
    option_long("system", "", "Connect to system service manager (default)"),
    JSON,
    LOWERCASE_J,
    option_long("url", "URL", "Upload to this address"),
    option_long(
        "key",
        "FILENAME",
        "Specify key in PEM format (default: \"/etc/ssl/private/systemd-report.pem\")",
    ),
    option_long(
        "cert",
        "FILENAME",
        "Specify certificate in PEM format (default: \"/etc/ssl/certs/systemd-report.pem\")",
    ),
    option_long(
        "trust",
        "FILENAME|all",
        "Specify CA certificate or disable checking (default: \"/etc/ssl/ca/trusted.pem\")",
    ),
    option_long(
        "network-timeout",
        "SEC",
        "Specify timeout for network upload operation",
    ),
    option_long(
        "extra-header",
        "NAME: VALUE",
        "Inject additional header into the upload request",
    ),
    option_long(
        "sign",
        "MODE",
        "Sign the report: no, best-effort, require-one, require-all",
    ),
    INTROSPECT_CLI,
];

static CLI: Cli<Args> = Cli {
    items: &[
        command(CommandDescription {
            names: &["systemd-report"],
            abstract_: "Acquire metrics from local sources.",
            man_pages: &["systemd-report(1)"],
            ..CommandDescription::EMPTY
        }),
        verb(
            verb_metrics,
            "metrics",
            &["[MATCH…]"],
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Acquire list of metrics and their values",
        )
        .data(Action::ListMetrics as usize),
        verb(
            verb_metrics,
            "describe",
            &["[MATCH…]"],
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Describe available metrics",
        )
        .data(Action::DescribeMetrics as usize),
        verb(
            verb_metrics,
            "generate",
            &["[MATCH…]"],
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Build a report with metrics",
        )
        .data(Action::Generate as usize),
        verb(
            verb_metrics,
            "upload",
            &["[MATCH…]"],
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Upload a report with metrics",
        )
        .data(Action::Upload as usize),
        verb_noarg(
            verb_list_sources,
            "list-sources",
            "Show list of known metrics sources",
        ),
        verb(verb_help, "help", &[], VERB_ANY, VERB_ANY, NO_FLAGS, ""),
    ],
    options: OPTIONS,
};

fn metric_compare(a: &Value, b: &Value) -> Ordering {
    fn string<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
        v.get(key).and_then(Value::as_str)
    }
    let fields = |v: &Value| {
        v.get("fields")
            .and_then(|f| json::format(f, FormatFlags::empty()).ok())
    };
    string(a, "name")
        .cmp(&string(b, "name"))
        .then_with(|| string(a, "object").cmp(&string(b, "object")))
        .then_with(|| fields(a).cmp(&fields(b)))
}

fn metrics_name_valid(metric_name: &str) -> bool {
    metric_name
        .rsplit_once('.')
        .is_some_and(|(interface, field)| {
            varlink_idl_interface_name_is_valid(interface) && varlink_idl_field_name_is_valid(field)
        })
}

fn metric_startswith_prefix(metric_name: &str, prefix: &str) -> bool {
    !prefix.is_empty()
        && metric_name
            .strip_prefix(prefix)
            .is_some_and(|m| m.starts_with('.'))
}

enum Verdict {
    Invalid,
    Match,
    Mismatch,
}

fn metrics_verdict(name: &str, matches: &[String], metric: &Value) -> Verdict {
    let Some(metric_name) = metric.get("name").and_then(Value::as_str) else {
        log_debug_errno!(
            Errno::EINVAL,
            "Failed to get metric name, assuming name is not valid"
        );
        return Verdict::Invalid;
    };
    if !metrics_name_valid(metric_name) {
        log_debug!("Metric name '{metric_name}' is not valid, skipping.");
        return Verdict::Invalid;
    }
    if !metric_startswith_prefix(metric_name, name) {
        log_debug!("Metric name '{metric_name}' does not match service name '{name}', skipping.");
        return Verdict::Invalid;
    }
    if !matches.is_empty()
        && !matches
            .iter()
            .any(|i| metric_name == i || metric_startswith_prefix(metric_name, i))
    {
        log_debug!("Metric '{metric_name}' does not match search, ignoring.");
        return Verdict::Mismatch;
    }
    Verdict::Match
}

fn take_metric(context: &mut Context, id: usize, reply: Reply) {
    let Some(li) = context.link_infos.get_mut(&id) else {
        return;
    };
    let name = &li.name;
    if let Some(error_id) = reply.error_id {
        match error_id.as_str() {
            ERROR_METHOD_NOT_FOUND | ERROR_METHOD_NOT_IMPLEMENTED => {
                log_debug!("Ignoring Varlink endpoint '{name}': {error_id}");
            }
            ERROR_DISCONNECTED => {
                log_warning!("Varlink connection to '{name}' disconnected prematurely, ignoring.");
            }
            ERROR_TIMEOUT => log_warning!("Varlink connection to '{name}' timed out, ignoring."),
            "io.systemd.Metrics.NoSuchMetric" => {
                log_debug!("Varlink connection to '{name}' reported no more metrics, ignoring.");
            }
            _ => log_warning!("Varlink error from '{name}', ignoring: {error_id}"),
        }
        return;
    }
    if li.n_metrics >= METRICS_PER_SOURCE_MAX {
        if !li.logged_metrics_per_source_max_reached {
            li.logged_metrics_per_source_max_reached = true;
            log_warning!(
                "Reached limit of {METRICS_PER_SOURCE_MAX} metrics, dropping further metrics from '{name}'."
            );
        }
        context.n_skipped_metrics += 1;
        return;
    }
    match metrics_verdict(name, &context.matches, &reply.parameters) {
        Verdict::Invalid => context.n_invalid_metrics += 1,
        Verdict::Mismatch => {}
        Verdict::Match => {
            context.metrics.push(reply.parameters);
            li.n_metrics += 1;
        }
    }
}

fn on_query_reply(context: &mut Context, id: usize, reply: Reply) {
    let continues = reply.flags.contains(ReplyFlags::CONTINUES);
    take_metric(context, id, reply);
    if continues {
        return;
    }
    if let Some(li) = context.link_infos.remove(&id) {
        li.client.close(context);
    }
    if context.link_infos.is_empty() {
        context.daemon.exit(0);
    }
}

fn call_collect(context: &mut Context, id: usize, name: &str, path: &str) -> Result {
    let mut vl = Varlink::connect_address(path)
        .map_err(|e| log_error_errno!(e, "Unable to connect to {path}"))?;
    vl.set_description(name);
    vl.set_relative_timeout(TIMEOUT_USEC);
    let method = match context.action {
        Action::DescribeMetrics => "io.systemd.Metrics.Describe",
        _ => "io.systemd.Metrics.List",
    };
    vl.observe(method, Value::NULL)
        .map_err(|e| log_error_errno!(e, "Failed to issue {method}() call"))?;
    let handler = Rc::new(move |context: &mut Context, _: &AttachedClient, reply| {
        on_query_reply(context, id, reply);
    });
    let client = AttachedClient::attach(context, vl, 0, handler)
        .map_err(|e| log_error_errno!(e, "Failed to attach varlink connection to event loop"))?;
    let li = LinkInfo {
        name: name.to_owned(),
        client,
        n_metrics: 0,
        logged_metrics_per_source_max_reached: false,
    };
    context.link_infos.insert(id, li);
    Ok(())
}

#[derive(Default)]
struct Metric {
    name: Option<String>,
    object: Option<String>,
    fields: Value,
    value: Value,
}

static METRIC_DISPATCH_TABLE: &[DispatchField<Metric>] = sd_varlink::dispatch_table! {
    Metric;
    "name",   VariantType::String, json::dispatch_string,  name,   json::MANDATORY;
    "object", VariantType::String, json::dispatch_string,  object, 0;
    "fields", _,                   json::dispatch_variant, fields, 0;
    "value",  _,                   json::dispatch_variant, value,  json::MANDATORY;
};

#[derive(Default)]
struct MetricDescription {
    name: Option<String>,
    kind: Option<String>,
    description: Option<String>,
}

static DESCRIPTION_DISPATCH_TABLE: &[DispatchField<MetricDescription>] = sd_varlink::dispatch_table! {
    MetricDescription;
    "name",        VariantType::String, json::dispatch_string, name,        json::MANDATORY;
    "type",        VariantType::String, json::dispatch_string, kind,        json::MANDATORY;
    "description", VariantType::String, json::dispatch_string, description, 0;
};

/// `None` for a reply that is not what the table wants.
fn parse_metric<T: Default>(
    m: &Value,
    table: &'static [DispatchField<T>],
    what: &str,
) -> Result<Option<T>> {
    let mut d = T::default();
    match json::dispatch(m, table, DispatchFlags::ALLOW_EXTENSIONS, &mut d) {
        Ok(_) => Ok(Some(d)),
        Err(_) => {
            let t = json::format(m, FormatFlags::empty())
                .map_err(|e| log_error_errno!(e, "Failed to format JSON"))?;
            log_warning!("Cannot parse {what}, skipping: {t}");
            Ok(None)
        }
    }
}

fn output_collected_list(context: &Context) -> Result<Table> {
    let mut table = Table::new(&["family", "object", "fields", "value"]);
    table.set_ersatz_string(TableErsatz::Dash);
    table.set_sort(&[0, 1, 2, 3]);
    for m in &context.metrics {
        let Some(d) = parse_metric(m, METRIC_DISPATCH_TABLE, "metric")? else {
            continue;
        };
        let fields = if m.get("fields").is_some() {
            CellData::Json(d.fields)
        } else {
            CellData::Empty
        };
        table.add_many([
            Cell::opt_string(d.name),
            Cell::opt_string(d.object),
            Cell::new(fields).weight(50),
            Cell::new(CellData::Json(d.value)).weight(50),
        ]);
    }
    Ok(table)
}

fn output_collected_describe(context: &Context) -> Result<Table> {
    let mut table = Table::new(&["family", "type", "description"]);
    table.set_ersatz_string(TableErsatz::Dash);
    table.set_sort(&[0, 1, 2]);
    for m in &context.metrics {
        let Some(d) = parse_metric(m, DESCRIPTION_DISPATCH_TABLE, "metric description")? else {
            continue;
        };
        table.add_many([
            Cell::opt_string(d.name),
            Cell::opt_string(d.kind),
            Cell::opt_string(d.description).weight(50),
        ]);
    }
    Ok(table)
}

fn print_table(args: &Args, mut table: Table, what: &str) -> Result {
    let json = args.json_format_flags.enabled();
    if !table.is_empty() || json {
        table.print_with_pager(args.json_format_flags, args.pager_flags, args.legend)?;
    }
    if args.legend && !json {
        let mut out = sd_basic::stdio::stdout();
        let _ = if table.is_empty() {
            writeln!(out, "No {what} available.")
        } else {
            writeln!(out, "\n{} {what} listed.", table.rows() - 1)
        };
    }
    Ok(())
}

fn output_collected(args: &Args, context: &mut Context) -> Result {
    context.metrics.sort_by(metric_compare);

    if args.json_format_flags.enabled() {
        for m in &context.metrics {
            json::dump(
                Some(m),
                args.json_format_flags | FormatFlags::FLUSH,
                &mut sd_basic::stdio::stdout(),
            )
            .map_err(|e| log_error_errno!(e, "Failed to write JSON"))?;
        }
        if context.metrics.is_empty() && args.legend {
            log_info!("No metrics collected.");
        }
        return Ok(());
    }

    let table = match context.action {
        Action::DescribeMetrics => output_collected_describe(context)?,
        _ => output_collected_list(context)?,
    };
    print_table(args, table, "metrics")
}

fn parse_metrics_matches(input: &[String]) -> Result<Vec<String>> {
    for i in input {
        if !metrics_name_valid(i) && !varlink_idl_interface_name_is_valid(i) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Match is not a valid family name or prefix: {i}"
            ));
        }
    }
    let mut matches = input.to_vec();
    matches.sort();
    matches.dedup();
    Ok(matches)
}

fn test_service_matches(service: &str, matches: &[String]) -> bool {
    matches.is_empty()
        || matches.iter().any(|i| {
            service == i
                || metric_startswith_prefix(i, service)
                || metric_startswith_prefix(service, i)
        })
}

/// The directory with the sockets, and the names of those that may have something.
fn readdir_sources(args: &Args, matches: &[String]) -> Result<(String, Vec<String>)> {
    let sources_path = runtime_directory_generic(args.runtime_scope, "systemd/report")
        .map_err(|e| log_error_errno!(e, "Failed to determine sources directory path"))?;
    log_debug!("Looking for metrics in '{sources_path}'.");

    let flags = RecurseDirFlags::IGNORE_DOT | RecurseDirFlags::ENSURE_TYPE;
    let entries = match readdir_all_at(AT_FDCWD, &sources_path, flags) {
        Err(Errno::ENOENT) => Vec::new(),
        r => r.map_err(|e| log_error_errno!(e, "Failed to enumerate '{sources_path}'"))?,
    };
    let names = entries
        .into_iter()
        .filter(|d| matches!(d.kind, libc::DT_SOCK | libc::DT_LNK))
        .filter_map(|d| d.name.into_string().ok())
        .filter(|name| {
            varlink_idl_interface_name_is_valid(name) && test_service_matches(name, matches)
        })
        .collect();
    Ok((sources_path, names))
}

/// Returns whether anybody was there to ask.
fn context_collect_metrics(args: &Args, context: &mut Context) -> Result<bool> {
    let (sources_path, names) = readdir_sources(args, &context.matches)?;
    for (id, name) in names.iter().enumerate() {
        if context.link_infos.len() >= METRICS_LINKS_MAX {
            context.n_skipped_sources += 1;
            break;
        }
        let _ = call_collect(context, id, name, &format!("{sources_path}/{name}"));
    }
    context.n_contacted_sources = context.link_infos.len();
    if context.n_contacted_sources == 0 {
        return Ok(false);
    }
    event_loop(context).map_err(|e| log_error_errno!(e, "Failed to run event loop"))?;
    Ok(true)
}

fn verb_metrics(argv: &[String], data: usize, args: &mut Args) -> Result<i32> {
    let action = ACTIONS[data];
    if matches!(action, Action::ListMetrics | Action::DescribeMetrics) {
        args.json_format_flags |= FormatFlags::SEQ;
    }

    let matches = parse_metrics_matches(argv.get(1..).unwrap_or_default())?;
    let mut context = Context::new(action, matches)
        .map_err(|e| log_error_errno!(e, "Failed to get event loop"))?;
    set_signal_exit(&mut context)
        .map_err(|e| log_error_errno!(e, "Failed to enable exit on SIGINT/SIGTERM"))?;

    if context_collect_metrics(args, &mut context)? {
        match action {
            Action::ListMetrics | Action::DescribeMetrics => output_collected(args, &mut context)?,
            Action::Generate => context_generate_report(args, &context)?,
            Action::Upload => context_upload_report(args, &context)?,
        }
    } else if args.legend {
        log_info!("No metrics sources found.");
    }

    let mut r = Ok(0);
    if context.n_skipped_sources > 0 {
        r = Err(log_full_synthetic!(
            LOG_WARNING,
            Errno::EUCLEAN,
            "Too many metrics sources, only {} sources contacted, {} sources skipped.",
            context.n_contacted_sources,
            context.n_skipped_sources
        ));
    }
    if context.n_invalid_metrics > 0 {
        r = Err(log_full_synthetic!(
            LOG_WARNING,
            Errno::EUCLEAN,
            "{} metrics are not valid.",
            context.n_invalid_metrics
        ));
    }
    if context.n_skipped_metrics > 0 {
        r = Err(log_full_synthetic!(
            LOG_WARNING,
            Errno::EUCLEAN,
            "Too many metrics, only {} metrics collected, {} metrics skipped.",
            context.metrics.len(),
            context.n_skipped_metrics
        ));
    }
    r
}

fn verb_list_sources(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let mut table = Table::new(&["source", "address"]);
    let (sources_path, names) = readdir_sources(args, &[])?;
    for name in names {
        let k = format!("{sources_path}/{name}");
        match chase(&k, None, ChaseFlags::MUST_BE_SOCKET) {
            Ok(resolved) => table.add_many([
                Cell::string(name),
                Cell::string(format!("unix:{}", resolved.path)),
            ]),
            Err(e) => {
                log_warning_errno!(e, "Failed to resolve '{k}', skipping");
            }
        }
    }
    print_table(args, table, "sources").map(|()| 0)
}

struct GenerateParameters {
    matches: Vec<String>,
    sign_mode: Option<ReportSignMode>,
}

static UNSIGNED_DISPATCH_TABLE: &[DispatchField<GenerateParameters>] = sd_varlink::dispatch_table! {
    GenerateParameters;
    "matches", VariantType::Array, json::dispatch_strv, matches, json::NULLABLE;
};

static SIGNED_DISPATCH_TABLE: &[DispatchField<GenerateParameters>] = sd_varlink::dispatch_table! {
    GenerateParameters;
    "matches", VariantType::Array,  json::dispatch_strv,               matches,   json::NULLABLE;
    "mode",    VariantType::String, dispatch_report_sign_varlink_mode, sign_mode, json::NULLABLE;
};

fn vl_method_generate_internal(
    args: &Args,
    link: &Link<()>,
    parameters: &Value,
    sign: bool,
) -> Result {
    let mut p = GenerateParameters {
        matches: Vec::new(),
        sign_mode: None,
    };
    let table = if sign {
        SIGNED_DISPATCH_TABLE
    } else {
        UNSIGNED_DISPATCH_TABLE
    };
    link.dispatch(parameters, table, &mut p)?;
    let Ok(matches) = parse_metrics_matches(&p.matches) else {
        return link.error_invalid_parameter_name("matches");
    };

    let mut context = Context::new(Action::Generate, matches)
        .map_err(|e| log_error_errno!(e, "Failed to allocate event loop"))?;
    context_collect_metrics(args, &mut context)?;
    let report = context_build_report(&context);
    if sign {
        let mode = p.sign_mode.unwrap_or(ReportSignMode::RequireOne);
        let s = context_sign_report_as_string(&report, mode, FormatFlags::empty())?;
        return link.reply(Builder::new().base64("reportData", &s));
    }
    link.reply(Builder::new().pair("report", report))
}

fn vl_method_generate(
    args: &mut Args,
    link: &Link<()>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    vl_method_generate_internal(args, link, parameters, false)
}

fn vl_method_generate_signed(
    args: &mut Args,
    link: &Link<()>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    vl_method_generate_internal(args, link, parameters, true)
}

fn vl_server(args: &mut Args) -> Result<i32> {
    let vs: Server<Args> = varlink_server_new(ServerFlags::MYSELF_ONLY | ServerFlags::ROOT_ONLY);
    vs.add_interface(&VL_INTERFACE_IO_SYSTEMD_REPORT)
        .map_err(|e| log_error_errno!(e, "Failed to add Varlink interface"))?;
    vs.bind_method_many(&[
        ("io.systemd.Report.Generate", vl_method_generate),
        (
            "io.systemd.Report.GenerateSigned",
            vl_method_generate_signed,
        ),
    ])
    .map_err(|e| log_error_errno!(e, "Failed to bind Varlink methods"))?;
    vs.loop_auto(args)
        .map_err(|e| log_error_errno!(e, "Failed to run Varlink event loop"))?;
    Ok(0)
}

fn verb_help(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    CLI.command_print_help(Some(args.pager_flags))
}

/// Returns what is left of the command line, or `None` if there is nothing more to do.
fn parse_argv(argv: Vec<OsString>, args: &mut Args) -> Result<Option<Vec<String>>> {
    let mut opts = CLI.option_parser(argv);
    while let Some(option) = opts.option_parse()? {
        let arg = || opts.arg();
        let text = || Some(arg().to_owned());
        match option {
            "help" => return CLI.command_print_help(Some(args.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "no-legend" => args.legend = false,
            "user" => args.runtime_scope = RuntimeScope::User,
            "system" => args.runtime_scope = RuntimeScope::System,
            "json" => match parse_json_argument(arg())? {
                Some(flags) => args.json_format_flags = flags,
                None => return Ok(None),
            },
            "j" => args.json_format_flags = FormatFlags::PRETTY_AUTO | FormatFlags::COLOR_AUTO,
            "url" => args.url = text(),
            "key" => args.key = text(),
            "cert" => args.cert = text(),
            "trust" => args.trust = text(),
            "network-timeout" => {
                args.network_timeout_usec = parse_sec(arg()).map_err(|e| {
                    log_error_errno_field!(e, "Failed to parse --network-timeout value: {}", arg())
                })?;
            }
            "extra-header" if arg().is_empty() => args.extra_headers.clear(),
            "extra-header" => {
                if !http_header_valid(arg()) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Invalid HTTP header: {}",
                        arg()
                    ));
                }
                args.extra_headers.push(arg().to_owned());
            }
            "sign" => {
                args.sign_mode = ReportSignMode::from_string(arg()).ok_or_else(|| {
                    log_error_synthetic!(Errno::EINVAL, "Failed to parse --sign= mode '{}'.", arg())
                })?;
            }
            "introspect-cli" => return CLI.introspect_cli(args.json_format_flags).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }
    Ok(Some(opts.args()))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let mut args = Args::default();
    if sd_varlink::invocation(InvocationFlags::ALLOW_ACCEPT)
        .map_err(|e| log_error_errno!(e, "Failed to check if invoked in Varlink mode"))?
    {
        return vl_server(&mut args);
    }
    let Some(verb_args) = parse_argv(argv, &mut args)? else {
        return Ok(0);
    };
    CLI.dispatch_verb(&verb_args, &mut args)
}

fn main() -> ExitCode {
    main_function(run)
}
