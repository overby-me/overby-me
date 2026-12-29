//! userdbctl: `src/userdb/userdbctl.c`

#[macro_use(print)]
extern crate sd_basic;

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libselinux.so.1";
}

mod credentials;

use std::ffi::{CString, OsString};
use std::fs::File;
use std::io::Write;
use std::os::fd::AsFd;
use std::process::ExitCode;

use nix::dir::Dir;
use nix::fcntl::OFlag;
use nix::sys::socket::{AddressFamily, SockFlag, SockType, socket};
use nix::sys::stat::Mode;
use sd_basic::ansi_color::{ansi_cyan, ansi_green, ansi_grey, ansi_highlight_green_red, ansi_red};
use sd_basic::env_util::set_unset_env;
use sd_basic::errno::{errno_of, errno_to_name};
use sd_basic::escape::{ShellEscapeFlags, quote_command_line};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::id128::{Id128, sd_id128_from_string};
use sd_basic::log::{LOG_DEBUG, LOG_ERR, SyntaxLocation, log_get_max_level};
use sd_basic::path_util::{path_is_absolute, path_is_normalized};
use sd_basic::socket_util::connect_unix_path;
use sd_basic::strv::strv_split_and_extend;
use sd_basic::uid_classification::{
    CONTAINER_UID_MAX, CONTAINER_UID_MIN, DYNAMIC_UID_MAX, DYNAMIC_UID_MIN, FOREIGN_UID_MAX,
    FOREIGN_UID_MIN, GREETER_UID_MAX, GREETER_UID_MIN, SYSTEM_UID_MAX,
};
use sd_basic::uid_range::{UidRange, UidRangeUsernsMode, uid_range_covers, uid_range_load_userns};
use sd_basic::user_util::{
    HOME_UID_MAX, HOME_UID_MIN, MAP_UID_MAX, MAP_UID_MIN, UID_INVALID, is_nologin_shell, parse_uid,
    uid_is_valid,
};
use sd_basic::virt::running_in_userns;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno,
    log_error_errno_field, log_info, log_syntax_errno_field, log_warning, log_warning_errno_field,
    string_table,
};
use sd_shared::format_table::{Cell, CellData, Table, TableErsatz};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    HELP, INTROSPECT_CLI, JSON, NO_LEGEND, NO_PAGER, Opt, OptionParserMode, POSITIONAL, VERSION,
    option, option_long, option_positional, option_short,
};
use sd_shared::pager::PagerFlags;
use sd_shared::parse_argument::{parse_boolean_argument, parse_json_argument};
use sd_shared::verbs::{Cli, CommandDescription, VERB_ANY, VerbFlags, command, verb};
use sd_userdb::user_record::{USER_DISPOSITION_MASK_ALL, UserDisposition, disposition_bit};
use sd_userdb::user_record_show::{group_record_show, user_record_show};
use sd_userdb::userdb::{
    UserDBFlags, UserDBIterator, groupdb_all, groupdb_by_name, groupdb_iterator_get,
    membershipdb_all, membershipdb_by_group, membershipdb_by_user, membershipdb_iterator_get,
    userdb_all, userdb_by_name, userdb_iterator_get,
};
use sd_userdb::{GroupRecord, UserDBMatch, UserRecord, UserRecordLoadFlags};
use sd_varlink::json::{self, Builder, FormatFlags, ParseFlags, Value};

const USERDB_DIR: &str = "/run/systemd/userdb/";

string_table! {
    pub enum Output {
        Classic = "classic",
        Table = "table",
        Friendly = "friendly",
        Json = "json",
    }
}

struct Args {
    output: Option<Output>,
    pager_flags: PagerFlags,
    legend: bool,
    services: Option<Vec<String>>,
    userdb_flags: UserDBFlags,
    json_format_flags: FormatFlags,
    chain: bool,
    disposition_mask: Option<u64>,
    uid_min: u32,
    uid_max: u32,
    uuid: Id128,
    fuzzy: bool,
    boundaries: bool,
    from_file: Option<Value>,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            output: None,
            pager_flags: PagerFlags::empty(),
            legend: true,
            services: None,
            userdb_flags: UserDBFlags::empty(),
            json_format_flags: FormatFlags::OFF,
            chain: false,
            disposition_mask: None,
            uid_min: 0,
            uid_max: UID_INVALID - 1,
            uuid: Id128::NULL,
            fuzzy: false,
            boundaries: true,
            from_file: None,
        }
    }
}

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    NO_PAGER,
    NO_LEGEND,
    option_long(
        "output",
        "MODE",
        "Select output mode (classic, friendly, table, json)",
    ),
    JSON,
    option_short("j", "", "Equivalent to --output=json"),
    option(
        "s",
        "service",
        "SERVICE[:SERVICE…]",
        "Query the specified service",
    ),
    option_long(
        "with-nss",
        "BOOL",
        "Control whether to include glibc NSS data",
    ),
    option_short(
        "N",
        "",
        "Do not synthesize or include glibc NSS data (Same as --synthesize=no --with-nss=no)",
    ),
    option_long("synthesize", "BOOL", "Synthesize root/nobody user"),
    option_long(
        "with-dropin",
        "BOOL",
        "Control whether to include drop-in records",
    ),
    option_long(
        "with-varlink",
        "BOOL",
        "Control whether to talk to services at all",
    ),
    option_long(
        "multiplexer",
        "BOOL",
        "Control whether to use the multiplexer",
    ),
    option_long("chain", "", "Chain another command"),
    option_positional(),
    option_long("uid-min", "ID", "Filter by minimum UID/GID (default 0)"),
    option_long(
        "uid-max",
        "ID",
        "Filter by maximum UID/GID (default 4294967294)",
    ),
    option_long("uuid", "UUID", "Filter by UUID"),
    option("z", "fuzzy", "", "Do a fuzzy name search"),
    option_long("disposition", "VALUE", "Filter by disposition"),
    option_short("I", "", "Equivalent to --disposition=intrinsic"),
    option_short("S", "", "Equivalent to --disposition=system"),
    option_short("R", "", "Equivalent to --disposition=regular"),
    option_long(
        "boundaries",
        "BOOL",
        "Show/hide UID/GID range boundaries in output",
    ),
    option_short("B", "", "Equivalent to --boundaries=no"),
    option("F", "from-file", "PATH", "Read JSON record from file"),
    INTROSPECT_CLI,
];

const NO_FLAGS: VerbFlags = VerbFlags::empty();

static CLI: Cli<Args> = Cli {
    items: &[
        command(CommandDescription {
            names: &["userdbctl"],
            abstract_: "Show user and group information.",
            man_pages: &["userdbctl(1)"],
            ..CommandDescription::EMPTY
        }),
        verb(
            verb_display_user,
            "user",
            &["[USER…]"],
            VERB_ANY,
            VERB_ANY,
            VerbFlags::DEFAULT,
            "Inspect user",
        ),
        verb(
            verb_display_group,
            "group",
            &["[GROUP…]"],
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Inspect group",
        ),
        verb(
            verb_display_memberships,
            "users-in-group",
            &["[GROUP…]"],
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Show users that are members of specified groups",
        ),
        verb(
            verb_display_memberships,
            "groups-of-user",
            &["[USER…]"],
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Show groups the specified users are members of",
        ),
        verb(
            verb_display_services,
            "services",
            &[],
            VERB_ANY,
            1,
            NO_FLAGS,
            "Show enabled database services",
        ),
        verb(
            verb_ssh_authorized_keys,
            "ssh-authorized-keys",
            &["USER"],
            2,
            VERB_ANY,
            NO_FLAGS,
            "Show SSH authorized keys for user",
        ),
        verb(
            verb_load_credentials,
            "load-credentials",
            &[],
            VERB_ANY,
            1,
            NO_FLAGS,
            "Write static user/group records from credentials",
        ),
        verb(verb_help, "help", &[], VERB_ANY, VERB_ANY, NO_FLAGS, ""),
    ],
    options: OPTIONS,
};

fn user_disposition_to_color(d: Option<UserDisposition>) -> &'static str {
    use UserDisposition::*;
    match d {
        Some(Intrinsic | Reserved) => ansi_red(),
        Some(System | Dynamic) => ansi_green(),
        Some(Container | Foreign) => ansi_cyan(),
        Some(Regular) | None => "",
    }
}

fn disposition_cell(d: Option<UserDisposition>) -> Cell {
    Cell::opt_string(d.map(UserDisposition::as_str))
}

fn warn_if_incomplete(incomplete: bool, kind: &str, name: Option<&str>) {
    if incomplete {
        let _ = sd_basic::stdio::stdout().flush();
        log_warning!(
            "Warning: lacking rights to acquire privileged fields of {kind} record of '{}', output incomplete.",
            name.unwrap_or_default()
        );
    }
}

/// Whether we show users or groups, with what is different then.
trait Kind {
    type Record;
    /// "user" or "group"
    const NAME: &'static str;
    const COLUMNS: &'static [&'static str];
    /// The columns whose numbers are aligned to the right
    const ID_COLUMNS: &'static [usize];
    const MAP: UidRangeUsernsMode;

    fn load(v: &Value, flags: UserRecordLoadFlags) -> Result<Self::Record>;
    fn by_name(name: &str, m: &UserDBMatch, flags: UserDBFlags) -> Result<Self::Record>;
    fn all(m: &UserDBMatch, flags: UserDBFlags) -> Result<UserDBIterator>;
    fn next(iterator: &mut UserDBIterator, m: &UserDBMatch) -> Result<Self::Record>;
    fn show(args: &Args, output: Output, record: &Self::Record, table: &mut Table);
    fn id_cell(id: u32) -> Cell;
    /// A row that is not about a record but about a range of IDs, which `order` puts in front of or behind the ID.
    fn boundary_row(
        tree: Glyph,
        name: &str,
        disposition: Option<&str>,
        id: u32,
        comment: String,
        order: i64,
    ) -> Vec<Cell>;
}

fn grey_or_empty(s: Option<&str>) -> Cell {
    s.map_or_else(Cell::empty, |s| Cell::string(s).color(ansi_grey()))
}

struct Users;

impl Kind for Users {
    type Record = UserRecord;
    const NAME: &'static str = "user";
    const COLUMNS: &'static [&'static str] = &[
        " ",
        "name",
        "disposition",
        "uid",
        "gid",
        "realname",
        "home",
        "shell",
        "order",
    ];
    const ID_COLUMNS: &'static [usize] = &[3, 4];
    const MAP: UidRangeUsernsMode = UidRangeUsernsMode::UidInside;

    fn load(v: &Value, flags: UserRecordLoadFlags) -> Result<UserRecord> {
        UserRecord::load(v, flags)
    }

    fn by_name(name: &str, m: &UserDBMatch, flags: UserDBFlags) -> Result<UserRecord> {
        userdb_by_name(name, Some(m), flags)
    }

    fn all(m: &UserDBMatch, flags: UserDBFlags) -> Result<UserDBIterator> {
        userdb_all(Some(m), flags)
    }

    fn next(iterator: &mut UserDBIterator, m: &UserDBMatch) -> Result<UserRecord> {
        userdb_iterator_get(iterator, Some(m))
    }

    fn show(args: &Args, output: Output, ur: &UserRecord, table: &mut Table) {
        let name = ur.user_name.as_deref();
        match output {
            Output::Classic if uid_is_valid(ur.uid) => print!(
                "{}:x:{}:{}:{}:{}:{}\n",
                name.unwrap_or_default(),
                ur.uid,
                ur.gid(),
                ur.real_name().unwrap_or_default(),
                ur.home_directory(),
                ur.shell()
            ),
            Output::Classic => {}
            Output::Json => {
                let _ = json::dump(
                    Some(&ur.json),
                    args.json_format_flags,
                    &mut sd_basic::stdio::stdout(),
                );
            }
            Output::Friendly => {
                user_record_show(ur, true);
                warn_if_incomplete(ur.incomplete, "user", name);
            }
            Output::Table => {
                let d = ur.disposition();
                let shell_color = if is_nologin_shell(ur.shell()) {
                    ansi_grey()
                } else {
                    ""
                };
                table.add_many([
                    Cell::string(""),
                    Cell::opt_string(name).color(user_disposition_to_color(d)),
                    disposition_cell(d),
                    Self::id_cell(ur.uid),
                    Groups::id_cell(ur.gid()),
                    Cell::opt_string(ur.real_name.as_deref().filter(|n| !n.is_empty())),
                    Cell::path(ur.home_directory()),
                    Cell::path(ur.shell()).color(shell_color),
                    Cell::int(0),
                ]);
            }
        }
    }

    fn id_cell(id: u32) -> Cell {
        Cell::new(CellData::Uid(id))
    }

    fn boundary_row(
        tree: Glyph,
        name: &str,
        disposition: Option<&str>,
        id: u32,
        comment: String,
        order: i64,
    ) -> Vec<Cell> {
        vec![
            Cell::string(glyph(tree)),
            Cell::string(name).color(ansi_grey()),
            grey_or_empty(disposition),
            Self::id_cell(id).color(ansi_grey()),
            Cell::empty(),
            Cell::string(comment).color(ansi_grey()),
            Cell::empty(),
            Cell::empty(),
            Cell::int(order),
        ]
    }
}

struct Groups;

impl Kind for Groups {
    type Record = GroupRecord;
    const NAME: &'static str = "group";
    const COLUMNS: &'static [&'static str] =
        &[" ", "name", "disposition", "gid", "description", "order"];
    const ID_COLUMNS: &'static [usize] = &[3];
    const MAP: UidRangeUsernsMode = UidRangeUsernsMode::GidInside;

    fn load(v: &Value, flags: UserRecordLoadFlags) -> Result<GroupRecord> {
        GroupRecord::load(v, flags)
    }

    fn by_name(name: &str, m: &UserDBMatch, flags: UserDBFlags) -> Result<GroupRecord> {
        groupdb_by_name(name, Some(m), flags)
    }

    fn all(m: &UserDBMatch, flags: UserDBFlags) -> Result<UserDBIterator> {
        groupdb_all(Some(m), flags)
    }

    fn next(iterator: &mut UserDBIterator, m: &UserDBMatch) -> Result<GroupRecord> {
        groupdb_iterator_get(iterator, Some(m))
    }

    fn show(args: &Args, output: Output, gr: &GroupRecord, table: &mut Table) {
        let name = gr.group_name.as_deref();
        match output {
            Output::Classic if uid_is_valid(gr.gid) => {
                print!(
                    "{}:x:{}:{}\n",
                    name.unwrap_or_default(),
                    gr.gid,
                    gr.members.join(",")
                );
            }
            Output::Classic => {}
            Output::Json => {
                let _ = json::dump(
                    Some(&gr.json),
                    args.json_format_flags,
                    &mut sd_basic::stdio::stdout(),
                );
            }
            Output::Friendly => {
                group_record_show(gr, true);
                warn_if_incomplete(gr.incomplete, "group", name);
            }
            Output::Table => {
                let d = gr.disposition();
                table.add_many([
                    Cell::string(""),
                    Cell::opt_string(name).color(user_disposition_to_color(d)),
                    disposition_cell(d),
                    Self::id_cell(gr.gid),
                    Cell::opt_string(gr.description.as_deref()),
                    Cell::int(0),
                ]);
            }
        }
    }

    fn id_cell(id: u32) -> Cell {
        Cell::new(CellData::Gid(id))
    }

    fn boundary_row(
        tree: Glyph,
        name: &str,
        disposition: Option<&str>,
        id: u32,
        comment: String,
        order: i64,
    ) -> Vec<Cell> {
        vec![
            Cell::string(glyph(tree)),
            Cell::string(name).color(ansi_grey()),
            grey_or_empty(disposition),
            Self::id_cell(id).color(ansi_grey()),
            Cell::string(comment).color(ansi_grey()),
            Cell::int(order),
        ]
    }
}

struct RangeInfo {
    first: u32,
    last: u32,
    name: &'static str,
    disposition: UserDisposition,
    /// Whether it is only used in user namespaces
    mapped: bool,
}

const fn range(
    first: u32,
    last: u32,
    name: &'static str,
    disposition: UserDisposition,
) -> RangeInfo {
    RangeInfo {
        first,
        last,
        name,
        disposition,
        mapped: false,
    }
}

const UID_RANGE_TABLE: &[RangeInfo] = &[
    range(1, SYSTEM_UID_MAX, "system", UserDisposition::System),
    range(
        GREETER_UID_MIN,
        GREETER_UID_MAX,
        "dynamic greeter",
        UserDisposition::Dynamic,
    ),
    range(
        DYNAMIC_UID_MIN,
        DYNAMIC_UID_MAX,
        "dynamic system",
        UserDisposition::Dynamic,
    ),
    range(
        CONTAINER_UID_MIN,
        CONTAINER_UID_MAX,
        "container",
        UserDisposition::Container,
    ),
    range(
        FOREIGN_UID_MIN,
        FOREIGN_UID_MAX,
        "foreign",
        UserDisposition::Foreign,
    ),
    range(
        HOME_UID_MIN,
        HOME_UID_MAX,
        "systemd-homed",
        UserDisposition::Regular,
    ),
    RangeInfo {
        mapped: true,
        ..range(MAP_UID_MIN, MAP_UID_MAX, "mapped", UserDisposition::Regular)
    },
];

/// Two rows, one in front of all records of a range and one behind them.
fn add_range<K: Kind>(
    table: &mut Table,
    name: &str,
    disposition: Option<UserDisposition>,
    first: u32,
    last: u32,
    comments: [String; 2],
) {
    let [first_comment, last_comment] = comments;
    let (down, up) = (glyph(Glyph::ArrowDown), glyph(Glyph::ArrowUp));
    let disposition = disposition.map(UserDisposition::as_str);
    let begin = format!("{down} begin {name} {}s {down}", K::NAME);
    table.add_many(K::boundary_row(
        Glyph::TreeTop,
        &begin,
        disposition,
        first,
        first_comment,
        -1,
    ));
    let end = format!("{up} end {name} {}s {up}", K::NAME);
    table.add_many(K::boundary_row(
        Glyph::TreeRight,
        &end,
        disposition,
        last,
        last_comment,
        1,
    ));
}

fn table_add_boundaries<K: Kind>(table: &mut Table, disposition_mask: u64, p: &UidRange) {
    for i in UID_RANGE_TABLE {
        if disposition_mask & disposition_bit(i.disposition) == 0
            || !uid_range_covers(p, i.first, i.last - i.first + 1)
            || i.mapped && running_in_userns() != Ok(true)
        {
            continue;
        }
        let comments = ["First", "Last"].map(|which| format!("{which} {} {}", i.name, K::NAME));
        add_range::<K>(
            table,
            i.name,
            Some(i.disposition),
            i.first,
            i.last,
            comments,
        );
    }
}

/// Shows what is not in the map of our user namespace.
fn table_add_map<K: Kind>(table: &mut Table, p: &UidRange) {
    let comments = || ["First", "Last"].map(|which| format!("{which} unavailable {}", K::NAME));
    let mut focus = 0u32;
    for x in &p.entries {
        if focus < x.start {
            add_range::<K>(table, "unavailable", None, focus, x.start - 1, comments());
        }
        focus = x.start.saturating_add(x.nr);
    }
    if focus < u32::MAX - 1 {
        add_range::<K>(table, "unavailable", None, focus, u32::MAX - 1, comments());
    }
}

fn service_not_available(kind: &str) -> Errno {
    log_error_synthetic!(
        Errno::EHOSTDOWN,
        "Selected {kind} database service is not available for this request."
    )
}

/// The iterator, `None` if there is nothing.
fn check_enumeration(r: Result<UserDBIterator>, what: &str) -> Result<Option<UserDBIterator>> {
    match r {
        Ok(iterator) => Ok(Some(iterator)),
        Err(Errno::ENOLINK) => {
            log_debug_errno_field!(
                Errno::ENOLINK,
                "No entries found. (Didn't check via Varlink.)"
            );
            Ok(None)
        }
        Err(Errno::ESRCH) => {
            log_debug_errno_field!(Errno::ESRCH, "No entries found.");
            Ok(None)
        }
        Err(e) => Err(log_error_errno!(e, "Failed to enumerate {what}")),
    }
}

fn verb_display<K: Kind>(argv: &[String], args: &Args) -> Result<i32> {
    let names = argv.get(1..).unwrap_or_default();
    let output = args.output.unwrap_or(
        if args.from_file.is_some() || !names.is_empty() && !args.fuzzy || args.uuid != Id128::NULL
        {
            Output::Friendly
        } else {
            Output::Table
        },
    );

    let mut table = Table::new(K::COLUMNS);
    for column in K::ID_COLUMNS {
        table.set_align_percent(*column, 100);
    }
    let order = K::COLUMNS.len() - 1;
    table.set_ersatz_string(TableErsatz::Dash);
    table.set_sort(&[3, order]);
    table.hide_column_from_display(&[order]);
    if !args.boundaries {
        table.hide_column_from_display(&[0]);
    }

    let disposition_mask = args.disposition_mask.unwrap_or(USER_DISPOSITION_MASK_ALL);
    let mut m = UserDBMatch {
        disposition_mask,
        uid_min: args.uid_min,
        uid_max: args.uid_max,
        uuid: args.uuid,
        ..Default::default()
    };
    let mut draw_separator = false;
    let mut show = |record: &K::Record, table: &mut Table| {
        if draw_separator && output == Output::Friendly {
            print!("\n");
        }
        K::show(args, output, record, table);
        draw_separator = true;
    };

    let kind = K::NAME;
    let mut ret = Ok(0);
    if let Some(v) = &args.from_file {
        if !names.is_empty() {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "No argument expected when invoked with --from-file=, refusing."
            ));
        }
        let flags = UserRecordLoadFlags::LOAD_MASK_SECRET | UserRecordLoadFlags::LOG;
        show(&K::load(v, flags)?, &mut table);
    } else if !names.is_empty() && !args.fuzzy {
        let title = if kind == "user" { "User" } else { "Group" };
        for i in names {
            let e = match K::by_name(i, &m, args.userdb_flags | UserDBFlags::PARSE_NUMERIC) {
                Ok(record) => {
                    show(&record, &mut table);
                    continue;
                }
                Err(e @ Errno::ESRCH) => log_error_synthetic!(e, "{title} {i} does not exist."),
                Err(Errno::EHOSTDOWN) => service_not_available(kind),
                Err(e @ Errno::ENOEXEC) => {
                    log_error_synthetic!(
                        e,
                        "{title} '{i}' exists but does not match specified filter."
                    )
                }
                Err(e) => log_error_errno!(e, "Failed to find {kind} {i}"),
            };
            ret = ret.and(Err(e));
        }
    } else {
        m.fuzzy_names = names.to_vec();
        if let Some(mut iterator) =
            check_enumeration(K::all(&m, args.userdb_flags), &format!("{kind}s"))?
        {
            loop {
                match K::next(&mut iterator, &m) {
                    Ok(record) => show(&record, &mut table),
                    Err(Errno::ESRCH) => break,
                    Err(Errno::EHOSTDOWN) => return Err(service_not_available(kind)),
                    Err(e) => return Err(log_error_errno!(e, "Failed to acquire next {kind}")),
                }
            }
        }
    }

    if output == Output::Table {
        let k = table.rows() - 1;
        if args.boundaries {
            match uid_range_load_userns(None, K::MAP) {
                Ok(p) => {
                    table_add_boundaries::<K>(&mut table, disposition_mask, &p);
                    table_add_map::<K>(&mut table, &p);
                }
                Err(e) => {
                    let id = if kind == "user" { "uid" } else { "gid" };
                    log_debug_errno!(e, "Failed to load /proc/self/{id}_map, ignoring");
                }
            }
        }
        if !table.is_empty() {
            table.print_with_pager(args.json_format_flags, args.pager_flags, args.legend)?;
        }
        if args.legend {
            if k > 0 {
                print!("\n{k} {kind}s listed.\n");
            } else {
                print!("No {kind}s.\n");
            }
        }
    }
    ret
}

fn verb_display_user(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    verb_display::<Users>(argv, args)
}

fn verb_display_group(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    verb_display::<Groups>(argv, args)
}

fn show_membership(args: &Args, output: Output, user: &str, group: &str, table: &mut Table) {
    match output {
        Output::Classic => print!("{user}:{group}\n"),
        Output::Json => {
            let v = Builder::new()
                .string("user", user)
                .string("group", group)
                .build();
            let _ = json::dump(
                Some(&v),
                args.json_format_flags,
                &mut sd_basic::stdio::stdout(),
            );
        }
        Output::Friendly => print!("{group}: {user}\n"),
        Output::Table => table.add_many([Cell::string(user), Cell::string(group)]),
    }
}

fn verb_display_memberships(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    if args.from_file.is_some() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--from-file= not supported when showing memberships, refusing."
        ));
    }
    let output = args.output.unwrap_or(Output::Table);
    let mut table = Table::new(&["user", "group"]);
    table.set_sort(&[0, 1]);

    let mut show_all = |mut iterator: UserDBIterator| loop {
        match membershipdb_iterator_get(&mut iterator) {
            Ok((user, group)) => show_membership(args, output, &user, &group, &mut table),
            Err(Errno::ESRCH) => return Ok(()),
            Err(Errno::EHOSTDOWN) => return Err(service_not_available("membership")),
            Err(e) => return Err(log_error_errno!(e, "Failed to acquire next membership")),
        }
    };
    if argv.len() <= 1
        && let Some(iterator) =
            check_enumeration(membershipdb_all(args.userdb_flags), "memberships")?
    {
        show_all(iterator)?;
    }
    for i in argv.iter().skip(1) {
        let iterator = if argv[0] == "users-in-group" {
            membershipdb_by_group(i, args.userdb_flags)
                .map_err(|e| log_error_errno!(e, "Failed to enumerate users in group"))?
        } else {
            membershipdb_by_user(i, args.userdb_flags)
                .map_err(|e| log_error_errno!(e, "Failed to enumerate groups of user"))?
        };
        show_all(iterator)?;
    }

    if output == Output::Table {
        if !table.is_empty() {
            table.print_with_pager(args.json_format_flags, args.pager_flags, args.legend)?;
        }
        if args.legend {
            if table.is_empty() {
                print!("No memberships.\n");
            } else {
                print!("\n{} memberships listed.\n", table.rows() - 1);
            }
        }
    }
    Ok(0)
}

fn verb_display_services(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    if args.from_file.is_some() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--from-file= not supported when showing services, refusing."
        ));
    }
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let mut d = match Dir::open(USERDB_DIR, flags, Mode::empty()) {
        Ok(d) => d,
        Err(Errno::ENOENT) => {
            log_info!("No services.");
            return Ok(0);
        }
        Err(e) => return Err(log_error_errno!(e, "Failed to open {USERDB_DIR}")),
    };
    let names = d
        .iter()
        .filter_map(|de| {
            de.map(|de| de.file_name().to_string_lossy().into_owned())
                .ok()
        })
        .filter(|name| !name.starts_with('.') && !name.ends_with('~'))
        .collect::<Vec<_>>();

    let mut t = Table::new(&["service", "listening"]);
    t.set_sort(&[0]);
    for name in names {
        let flags = SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK;
        let fd = socket(AddressFamily::Unix, SockType::Stream, flags, None)
            .map_err(|e| log_error_errno!(e, "Failed to allocate AF_UNIX/SOCK_STREAM socket"))?;
        let r = connect_unix_path(fd.as_fd(), d.as_fd(), &name);
        let listening = match r {
            Ok(()) => "yes".to_owned(),
            Err(e) => match errno_to_name(e as i32) {
                Some(errno) => format!("No ({errno})"),
                None => format!("No ({})", e as i32),
            },
        };
        t.add_many([
            Cell::string(name),
            Cell::string(listening).color(ansi_highlight_green_red(r.is_ok())),
        ]);
    }
    if !t.is_empty() {
        t.print_with_pager(args.json_format_flags, args.pager_flags, args.legend)?;
    }
    if args.legend && args.output != Some(Output::Json) {
        if t.is_empty() {
            print!("No services.\n");
        } else {
            print!("\n{} services listed.\n", t.rows() - 1);
        }
    }
    Ok(0)
}

/// Runs the program in our place. Returns if that fails, which is an error unless it does not exist.
fn chain_invoke(chain: &[String]) -> Result {
    if log_get_max_level() >= LOG_DEBUG {
        log_debug!(
            "Chain invoking: {}",
            quote_command_line(chain, ShellEscapeFlags::EMPTY)
        );
    }
    let _ = sd_basic::stdio::stdout().flush();
    let argv: Vec<CString> = chain
        .iter()
        .filter_map(|a| CString::new(a.as_str()).ok())
        .collect();
    match nix::unistd::execv(&argv[0], &argv) {
        Err(Errno::ENOENT) => {
            log_warning_errno_field!(
                Errno::ENOENT,
                "Chain executable '{}' does not exist, ignoring chain invocation.",
                chain[0]
            );
            Ok(())
        }
        Err(e) => Err(log_error_errno!(
            e,
            "Failed to invoke chain executable '{}'",
            chain[0]
        )),
        Ok(never) => match never {},
    }
}

fn verb_ssh_authorized_keys(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let invalid = |message: String| Err(log_error_synthetic!(Errno::EINVAL, "{message}"));
    if args.from_file.is_some() {
        return invalid(
            "--from-file= not supported when showing SSH authorized keys, refusing.".into(),
        );
    }
    let (username, chain) = (&argv[1], &argv[2..]);
    if args.chain {
        let Some(program) = chain.first() else {
            return invalid("No chain command line specified, refusing.".into());
        };
        let refuse = |what| {
            invalid(format!(
                "Chain invocation of ssh-authorized-keys commands requires {what} program path (got '{program}')."
            ))
        };
        if !path_is_absolute(program) {
            return refuse("an absolute");
        }
        if !path_is_normalized(program) {
            return refuse("a normalized");
        }
    } else if !chain.is_empty() {
        return invalid("Too many arguments.".into());
    }

    let mut r = match userdb_by_name(username, None, args.userdb_flags) {
        Ok(ur) => {
            if ur.ssh_authorized_keys.is_empty() {
                log_debug!("User record for {username} has no public SSH keys.");
            }
            for i in &ur.ssh_authorized_keys {
                print!("{i}\n");
            }
            warn_if_incomplete(ur.incomplete, "user", ur.user_name.as_deref());
            Ok(())
        }
        Err(e @ Errno::ESRCH) => Err(log_error_errno_field!(e, "User {username} does not exist.")),
        Err(Errno::EHOSTDOWN) => Err(service_not_available("user")),
        Err(e @ Errno::EINVAL) => Err(log_error_synthetic!(
            e,
            "Failed to find user {username}: {} (Invalid user name?)",
            sd_basic::errno::strerror(e)
        )),
        Err(e) => Err(log_error_errno!(e, "Failed to find user {username}")),
    };

    // sshd only calls one program, so this gives others a chance even if we have no keys.
    if args.chain {
        r = r.and(chain_invoke(chain));
    }
    r.map(|()| 0)
}

fn verb_load_credentials(_: &[String], _: usize, _: &mut Args) -> Result<i32> {
    credentials::load_credentials().map(|()| 0)
}

fn verb_help(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    CLI.command_print_help(Some(args.pager_flags))
}

fn parse_from_file(arg: &str) -> Result<Option<Value>> {
    if arg.is_empty() {
        return Ok(None);
    }
    let (name, r) = if arg == "-" {
        (
            "<stdin>",
            json::parse_file(
                &mut std::io::stdin().lock(),
                Some("<stdin>"),
                ParseFlags::MUST_BE_OBJECT,
            ),
        )
    } else {
        let r = File::open(arg)
            .map_err(|e| json::ParseError {
                errno: errno_of(&e),
                line: 0,
                column: 0,
            })
            .and_then(|mut f| json::parse_file(&mut f, Some(arg), ParseFlags::MUST_BE_OBJECT));
        (arg, r)
    };
    r.map(Some).map_err(|e| {
        let at = SyntaxLocation {
            unit: None,
            config_file: Some(name),
            config_line: e.line,
        };
        log_syntax_errno_field!(at, LOG_ERR, e.errno, "JSON parse failure.")
    })
}

/// Returns what is left of the command line, or `None` if there is nothing more to do.
fn parse_argv(argv: Vec<OsString>, args: &mut Args) -> Result<Option<Vec<String>>> {
    use UserDBFlags as F;

    // The option adds to it, so that more services can be given in several places.
    if let Ok(e) = std::env::var("SYSTEMD_ONLY_USERDB") {
        args.services = Some(
            e.split(':')
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect(),
        );
    }

    let synthesize = F::DONT_SYNTHESIZE_INTRINSIC | F::DONT_SYNTHESIZE_FOREIGN;
    let mut verb_args = Vec::new();
    let mut opts = CLI
        .option_parser(argv)
        .mode(OptionParserMode::ReturnPositionalArgs);
    while let Some(option) = opts.option_parse()? {
        let arg = || opts.arg();
        let boolean = || parse_boolean_argument(&format!("--{option}="), Some(arg()));
        let mut add_disposition = |d| *args.disposition_mask.get_or_insert(0) |= disposition_bit(d);
        match option {
            "help" => return CLI.command_print_help(Some(args.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "no-legend" => args.legend = false,
            "output" if arg() == "help" => {
                for output in Output::ALL {
                    print!("{output}\n");
                }
                return Ok(None);
            }
            "output" => {
                let output = Output::from_string(arg()).ok_or_else(|| {
                    log_error_errno_field!(Errno::EINVAL, "Invalid --output= mode: {}", arg())
                })?;
                args.output = Some(output);
                args.json_format_flags = if output == Output::Json {
                    FormatFlags::PRETTY | FormatFlags::COLOR_AUTO
                } else {
                    FormatFlags::OFF
                };
            }
            "json" => match parse_json_argument(arg())? {
                Some(flags) => {
                    args.json_format_flags = flags;
                    args.output = flags.enabled().then_some(Output::Json);
                }
                None => return Ok(None),
            },
            "j" => {
                args.json_format_flags = FormatFlags::PRETTY | FormatFlags::COLOR_AUTO;
                args.output = Some(Output::Json);
            }
            "service" if arg().is_empty() => args.services = None,
            "service" => {
                strv_split_and_extend(
                    args.services.get_or_insert_default(),
                    arg(),
                    Some(":"),
                    true,
                )
                .map_err(|e| log_error_errno!(e, "Failed to parse -s/--service= argument"))?;
            }
            "with-nss" => {
                let b = boolean()?;
                args.userdb_flags.set(F::EXCLUDE_NSS, !b);
            }
            "N" => args.userdb_flags |= F::EXCLUDE_NSS | synthesize,
            "synthesize" => {
                let b = boolean()?;
                args.userdb_flags.set(synthesize, !b);
            }
            "with-dropin" => {
                let b = boolean()?;
                args.userdb_flags.set(F::EXCLUDE_DROPIN, !b);
            }
            "with-varlink" => {
                let b = boolean()?;
                args.userdb_flags.set(F::EXCLUDE_VARLINK, !b);
            }
            "multiplexer" => {
                let b = boolean()?;
                args.userdb_flags.set(F::AVOID_MULTIPLEXER, !b);
            }
            "chain" => args.chain = true,
            POSITIONAL => verb_args.push(arg().to_owned()),
            "uid-min" => {
                args.uid_min = parse_uid(arg()).map_err(|e| {
                    log_error_errno_field!(e, "Failed to parse --uid-min= value: {}", arg())
                })?;
            }
            "uid-max" => {
                args.uid_max = parse_uid(arg()).map_err(|e| {
                    log_error_errno_field!(e, "Failed to parse --uid-max= value: {}", arg())
                })?;
            }
            "uuid" => {
                args.uuid = sd_id128_from_string(arg()).map_err(|e| {
                    log_error_errno_field!(e, "Failed to parse --uuid= value: {}", arg())
                })?;
            }
            "fuzzy" => args.fuzzy = true,
            "disposition" => {
                let d = UserDisposition::from_string(arg()).ok_or_else(|| {
                    log_error_errno_field!(Errno::EINVAL, "Unknown user disposition: {}", arg())
                })?;
                add_disposition(d);
            }
            "I" => add_disposition(UserDisposition::Intrinsic),
            "S" => add_disposition(UserDisposition::System),
            "R" => add_disposition(UserDisposition::Regular),
            "boundaries" => args.boundaries = parse_boolean_argument("boundaries", Some(arg()))?,
            "B" => args.boundaries = false,
            "from-file" => args.from_file = parse_from_file(arg())?,
            "introspect-cli" => return CLI.introspect_cli(args.json_format_flags).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }

        // The verb, the user and the program: what follows are its arguments, even if they look like ours.
        if args.chain && verb_args.len() >= 3 {
            opts.stop();
            break;
        }
    }

    if args.uid_min > args.uid_max {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Minimum UID/GID {} is above maximum UID/GID {}, refusing.",
            args.uid_min,
            args.uid_max
        ));
    }
    if args.from_file.is_some() {
        args.boundaries = false;
    }
    verb_args.extend(opts.args());
    Ok(Some(verb_args))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let mut args = Args::default();
    let Some(verb_args) = parse_argv(argv, &mut args)? else {
        return Ok(0);
    };

    // The lookups look at the environment themselves.
    let services = args.services.as_ref().map(|s| s.join(":"));
    set_unset_env("SYSTEMD_ONLY_USERDB", services.as_deref(), true)
        .map_err(|e| log_error_errno!(e, "Failed to set $SYSTEMD_ONLY_USERDB"))?;
    if let Some(services) = services {
        log_info!("Enabled services: {services}");
    }
    CLI.dispatch_verb(&verb_args, &mut args)
}

fn main() -> ExitCode {
    main_function(run)
}
