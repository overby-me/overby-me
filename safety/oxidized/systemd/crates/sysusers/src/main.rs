//! systemd-sysusers: `src/sysusers/sysusers.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libcrypt.so.2", "libselinux.so.1";
    suggested: "libcrypto.so.4", "libcryptsetup.so.12";
}

mod files;
mod parse_line;

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::BufReader;
use std::os::fd::OwnedFd;
use std::process::ExitCode;

use indexmap::IndexMap;
use nix::fcntl::OFlag;
use nix::sys::stat::{Mode, umask};
use nix::unistd::{Gid, Group, Uid, User};
use sd_basic::chase::{ChaseFlags, chase_and_open, chase_and_stat};
use sd_basic::conf_files::{conf_file_read, conf_files_list_with_replacement};
use sd_basic::constants::conf_paths;
use sd_basic::creds_util::get_credentials_dir;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::image_policy::{ImagePolicy, parse_image_policy_argument};
use sd_basic::label_util::{mac_init, mac_label_context_new};
use sd_basic::libaudit_util::open_audit_fd_or_warn;
use sd_basic::path_util::{path_equal, path_is_absolute, path_join};
use sd_basic::selinux_util::LabelContext;
use sd_basic::uid_classification::{
    SYSTEM_ALLOC_GID_MIN, SYSTEM_ALLOC_UID_MIN, SYSTEM_GID_MAX, SYSTEM_UID_MAX,
    UgidAllocationRange, read_login_defs,
};
use sd_basic::uid_range::{
    UidRange, uid_range_add, uid_range_contains, uid_range_is_empty, uid_range_next_lower,
};
use sd_basic::user_util::{fgetgrent_sane, fgetpwent_sane, take_etc_passwd_lock};
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_error_errno_field, log_info, log_warning,
    log_warning_errno,
};
use sd_dissect::dissect_image::{DissectImageFlags, mount_image_privately_interactively};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    CAT_CONFIG, HELP, INTROSPECT_CLI, NO_PAGER, Opt, TLDR, VERSION, option, option_group,
    option_long,
};
use sd_shared::pager::{PagerFlags, pager_open};
use sd_shared::parse_argument::parse_path_argument;
use sd_shared::pretty_print::{CatFlags, cat_files};
use sd_shared::verbs::{Cli, CommandDescription, Item as CliItem, command, should_bypass};
use sd_varlink::json::FormatFlags;

use parse_line::parse_line;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ItemType {
    AddUser,
    AddGroup,
}

impl ItemType {
    fn as_str(self) -> &'static str {
        match self {
            Self::AddUser => "user",
            Self::AddGroup => "group",
        }
    }
}

/// An account to create.
#[derive(Clone, Debug)]
struct Item {
    type_: ItemType,
    name: String,
    group_name: Option<String>,
    /// Files whose owner shall be used.
    uid_path: Option<String>,
    gid_path: Option<String>,
    description: Option<String>,
    home: Option<String>,
    shell: Option<String>,

    gid: Option<libc::gid_t>,
    uid: Option<libc::uid_t>,
    /// The group with the GID must exist, and it does not matter whether the UID clashes with a GID.
    id_set_strict: bool,

    /// Unless it is implied by another line.
    location: Option<(String, u32)>,
    locked: bool,
    todo_user: bool,
    todo_group: bool,
}

impl Item {
    fn new(type_: ItemType, name: &str) -> Self {
        Self {
            type_,
            name: name.into(),
            group_name: None,
            uid_path: None,
            gid_path: None,
            description: None,
            home: None,
            shell: None,
            gid: None,
            uid: None,
            id_set_strict: false,
            location: None,
            locked: false,
            todo_user: false,
            todo_group: false,
        }
    }
}

struct Args {
    root: Option<String>,
    image: Option<String>,
    cat_flags: CatFlags,
    replace: Option<String>,
    dry_run: bool,
    inline: bool,
    pager_flags: PagerFlags,
    image_policy: Option<ImagePolicy>,
    /// Configuration files, or lines with --inline.
    config: Vec<String>,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            root: None,
            image: None,
            cat_flags: CatFlags::CONFIG_OFF,
            replace: None,
            dry_run: false,
            inline: false,
            pager_flags: PagerFlags::empty(),
            image_policy: None,
            config: Vec::new(),
        }
    }
}

/// /etc/passwd or /etc/group. If something is listed twice the first entry counts.
#[derive(Default)]
struct Database {
    by_name: HashMap<String, u32>,
    by_id: HashMap<u32, String>,
}

struct Context {
    args: Args,
    /// For the labels of files below `--root=`.
    label_context: Option<LabelContext>,
    audit_fd: Option<OwnedFd>,

    items: Vec<Item>,
    // The values are indices into `items`.
    users: IndexMap<String, usize>,
    groups: IndexMap<String, usize>,
    todo_uids: IndexMap<libc::uid_t, usize>,
    todo_gids: IndexMap<libc::gid_t, usize>,
    /// By group.
    members: IndexMap<String, Vec<String>>,

    passwd: Database,
    group: Database,

    /// Where the search for a free ID has got to.
    search_uid: libc::uid_t,
    /// What to warn about once it matters: that an ID is about to be chosen.
    login_defs: Option<UgidAllocationRange>,
    uid_range: Option<UidRange>,
}

impl Context {
    fn new(args: Args) -> Self {
        Self {
            args,
            label_context: None,
            audit_fd: None,
            items: Vec::new(),
            users: IndexMap::new(),
            groups: IndexMap::new(),
            todo_uids: IndexMap::new(),
            todo_gids: IndexMap::new(),
            members: IndexMap::new(),
            passwd: Database::default(),
            group: Database::default(),
            search_uid: libc::uid_t::MAX,
            login_defs: None,
            uid_range: None,
        }
    }

    fn root(&self) -> Option<&str> {
        self.args.root.as_deref()
    }
}

const ITEMS: &[CliItem<()>] = &[command(CommandDescription {
    names: &["systemd-sysusers"],
    abstract_: "Create system user and group accounts.",
    argspec: &["[CONFIGURATION FILE…]"],
    man_pages: &["systemd-sysusers.service(8)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    option_group("Commands"),
    CAT_CONFIG,
    TLDR,
    HELP,
    VERSION,
    option_group("Options"),
    option_long("root", "PATH", "Operate on an alternate filesystem root"),
    option_long("image", "PATH", "Operate on disk image as filesystem root"),
    option_long(
        "image-policy",
        "POLICY",
        "Specify disk image dissection policy",
    ),
    option_long("replace", "PATH", "Treat arguments as replacement for PATH"),
    option("n", "dry-run", "", "Just print what would be done"),
    option_long("inline", "", "Treat arguments as configuration lines"),
    NO_PAGER,
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args::default();
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "cat-config" => args.cat_flags = CatFlags::CONFIG_ON,
            "tldr" => args.cat_flags = CatFlags::TLDR,
            "help" => return CLI.command_print_help(Some(args.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "root" => args.root = parse_path_argument(opts.arg(), false)?,
            "image" => args.image = parse_path_argument(opts.arg(), false)?,
            "image-policy" => args.image_policy = Some(parse_image_policy_argument(opts.arg())?),
            "replace" => {
                if !path_is_absolute(opts.arg()) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "The argument to --replace= must be an absolute path."
                    ));
                }
                if !opts.arg().ends_with(".conf") {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "The argument to --replace= must have the extension '.conf'."
                    ));
                }
                args.replace = Some(opts.arg().into());
            }
            "dry-run" => args.dry_run = true,
            "inline" => args.inline = true,
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }
    args.config = opts.args();

    let cat = args.cat_flags != CatFlags::CONFIG_OFF;
    let message = if args.replace.is_some() && cat {
        "Option --replace= is not supported with --cat-config/--tldr."
    } else if args.inline && cat {
        "Option --inline is not supported with --cat-config/--tldr."
    } else if args.replace.is_some() && args.config.is_empty() {
        "When --replace= is given, some configuration items must be specified."
    } else if args.image.is_some() && args.root.is_some() {
        "Use either --root= or --image=, the combination of both is not supported."
    } else {
        return Ok(Some(args));
    };
    Err(log_error_synthetic!(Errno::EINVAL, "{message}"))
}

fn cat_config(args: &Args) -> Result {
    let dirs = conf_paths("sysusers.d");
    let (files, _) =
        conf_files_list_with_replacement(args.root.as_deref(), &dirs, args.replace.as_deref())?;
    pager_open(args.pager_flags);
    cat_files(None, &files, args.cat_flags)
}

/// Reads the next entry: its name and ID.
type NextEntry = fn(&mut BufReader<File>) -> Result<Option<(String, u32)>>;

impl Database {
    fn load(root: Option<&str>, path: &str, next: NextEntry) -> Result<Self> {
        let mut db = Self::default();
        let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC;
        let fd = match chase_and_open(path, root, ChaseFlags::PREFIX_ROOT, flags) {
            Ok(fd) => fd,
            Err(Errno::ENOENT) => return Ok(db),
            Err(e) => return Err(e),
        };
        let mut f = BufReader::new(File::from(fd));
        while let Some((name, id)) = next(&mut f)? {
            if db.by_name.contains_key(&name) {
                log_debug!("{path}: '{name}' is listed twice, ignoring duplicate ID.");
            }
            if db.by_id.contains_key(&id) {
                log_debug!("{path}: ID {id} is listed twice, ignoring duplicate name.");
            }
            db.by_name.entry(name.clone()).or_insert(id);
            db.by_id.entry(id).or_insert(name);
        }
        Ok(db)
    }
}

/// The result of an NSS lookup. An unexpected error is as good as that there is no such entry.
fn nss<T>(r: nix::Result<Option<T>>, what: std::fmt::Arguments) -> Option<T> {
    r.unwrap_or_else(|e| {
        log_warning_errno!(
            e,
            "Unexpected failure while looking up {what} via NSS, assuming it doesn't exist"
        );
        None
    })
}

impl Context {
    /// Whether the UID is free. A group with the same number is a problem unless it has the same name.
    fn uid_is_ok(&self, uid: libc::uid_t, name: &str, check_with_gid: bool) -> bool {
        if self.todo_uids.contains_key(&uid) || self.passwd.by_id.contains_key(&uid) {
            return false;
        }
        if check_with_gid
            && (self
                .todo_gids
                .get(&uid)
                .is_some_and(|i| self.items[*i].name != name)
                || self.group.by_id.get(&uid).is_some_and(|n| n != name))
        {
            return false;
        }
        if self.args.root.is_some() {
            return true;
        }
        // To avoid clashes with LDAP and the like.
        if nss(
            User::from_uid(Uid::from_raw(uid)),
            format_args!("UID '{uid}'"),
        )
        .is_some()
        {
            return false;
        }
        !check_with_gid
            || nss(
                Group::from_gid(Gid::from_raw(uid)),
                format_args!("GID '{uid}'"),
            )
            .is_none_or(|g| g.name == name)
    }

    fn gid_is_ok(&self, gid: libc::gid_t, groupname: &str, check_with_uid: bool) -> bool {
        if self.todo_gids.contains_key(&gid) || self.group.by_id.contains_key(&gid) {
            return false;
        }
        if check_with_uid
            && (self
                .todo_uids
                .get(&gid)
                .is_some_and(|i| self.items[*i].name != groupname)
                || self.passwd.by_id.get(&gid).is_some_and(|n| n != groupname))
        {
            return false;
        }
        if self.args.root.is_some() {
            return true;
        }
        nss(
            Group::from_gid(Gid::from_raw(gid)),
            format_args!("GID '{gid}'"),
        )
        .is_none()
            && !(check_with_uid
                && nss(
                    User::from_uid(Uid::from_raw(gid)),
                    format_args!("GID '{gid}'"),
                )
                .is_some())
    }

    /// The owner and group of a file, if there is one.
    fn owner(&self, path: Option<&String>) -> Option<(libc::uid_t, libc::gid_t)> {
        let st = chase_and_stat(path?, self.root(), ChaseFlags::PREFIX_ROOT).ok()?;
        Some((st.st_uid, st.st_gid))
    }

    /// The group of the file for the GID, or else that of the one for the UID.
    fn gid_from_file(&self, i: &Item) -> Option<libc::gid_t> {
        self.owner(i.gid_path.as_ref())
            .or_else(|| self.owner(i.uid_path.as_ref()))
            .map(|(_, gid)| gid)
    }

    /// The owner of the file for the UID, or else the number of the group of the one for the GID.
    fn uid_from_file(&self, i: &Item) -> Option<libc::uid_t> {
        self.owner(i.uid_path.as_ref())
            .map(|(uid, _)| uid)
            .or_else(|| self.owner(i.gid_path.as_ref()).map(|(_, gid)| gid))
    }

    fn in_range(&self, id: u32) -> bool {
        id > 0
            && self
                .uid_range
                .as_ref()
                .is_some_and(|r| uid_range_contains(r, id))
    }

    fn maybe_emit_login_defs_warning(&mut self) {
        let Some(defs) = self.login_defs.take() else {
            return;
        };
        let ranges = [
            (
                "UID",
                (defs.system_alloc_uid_min, defs.system_uid_max),
                (SYSTEM_ALLOC_UID_MIN, SYSTEM_UID_MAX),
            ),
            (
                "GID",
                (defs.system_alloc_gid_min, defs.system_gid_max),
                (SYSTEM_ALLOC_GID_MIN, SYSTEM_GID_MAX),
            ),
        ];
        for (what, (min, max), (built_in_min, built_in_max)) in ranges {
            if (min, max) != (built_in_min, built_in_max) {
                log_warning!(
                    "login.defs specifies {what} allocation range {min}–{max} that is different than the built-in defaults ({built_in_min}–{built_in_max})"
                );
            }
        }
    }

    /// The next lower ID that is fine, from the same pool for users and groups.
    fn find_free(&mut self, ok: impl Fn(&Self, u32) -> bool) -> Result<u32> {
        self.maybe_emit_login_defs_warning();
        let range = self.uid_range.clone().unwrap_or_default();
        loop {
            self.search_uid = uid_range_next_lower(&range, self.search_uid)?;
            if ok(self, self.search_uid) {
                return Ok(self.search_uid);
            }
        }
    }

    fn add_user(&mut self, n: usize) -> Result {
        let i = self.items[n].clone();
        let name = i.name.as_str();
        if let Some(uid) = self.passwd.by_name.get(name) {
            log_debug!("User {name} already exists.");
            self.items[n].uid = Some(*uid);
            return Ok(());
        }
        if self.args.root.is_none()
            && let Some(p) = nss(User::from_name(name), format_args!("user '{name}'"))
        {
            log_debug!("User {name} already exists.");
            self.items[n].uid = Some(p.uid.as_raw());
            self.items[n].description = Some(p.gecos.to_string_lossy().into_owned());
            return Ok(());
        }

        // The suggested number
        let mut found = i.uid;
        if let Some(uid) = i.uid
            && !self.uid_is_ok(uid, name, !i.id_set_strict)
        {
            log_info!("Suggested user ID {uid} for {name} already used.");
            found = None;
        }
        // That of the file
        if found.is_none()
            && let Some(candidate) = self.uid_from_file(&i)
        {
            if !self.in_range(candidate) {
                log_debug!("User ID {candidate} of file not suitable for {name}.");
            } else if self.uid_is_ok(candidate, name, true) {
                found = Some(candidate);
            } else {
                log_debug!("User ID {candidate} of file for {name} is already used.");
            }
        }
        // That of the group
        let uid = match found.or_else(|| i.gid.filter(|gid| self.uid_is_ok(*gid, name, true))) {
            Some(uid) => uid,
            None => self
                .find_free(|c, uid| c.uid_is_ok(uid, name, true))
                .inspect_err(|e| {
                    log_error_errno_field!(e, "No free user ID available for {name}.");
                })?,
        };

        let gid = i.gid.unwrap_or(0);
        self.items[n].uid = Some(uid);
        if self.todo_uids.contains_key(&uid) {
            return Err(log_error_errno_field!(
                Errno::EEXIST,
                "Requested user {name} with UID {uid} and gid{gid} to be created is duplicated or conflicts \
                 with another user."
            ));
        }
        self.todo_uids.insert(uid, n);
        self.items[n].todo_user = true;
        log_info!(
            "Creating user '{name}' ({}) with UID {uid} and GID {gid}.",
            i.description.as_deref().unwrap_or("n/a")
        );
        Ok(())
    }

    fn get_gid_by_name(&self, name: &str) -> Option<libc::gid_t> {
        if let Some(gid) = self.group.by_name.get(name) {
            return Some(*gid);
        }
        if self.args.root.is_some() {
            return None;
        }
        nss(Group::from_name(name), format_args!("group '{name}'")).map(|g| g.gid.as_raw())
    }

    fn add_group(&mut self, n: usize) -> Result {
        let i = self.items[n].clone();
        let name = i.name.as_str();
        if let Some(gid) = self.get_gid_by_name(name) {
            log_debug!("Group {name} already exists.");
            self.items[n].gid = Some(gid);
            return Ok(());
        }

        // The suggested number
        let mut found = i.gid;
        if let Some(gid) = i.gid {
            let free = self.gid_is_ok(gid, name, false);
            if i.id_set_strict {
                if free {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Failed to create {name}: please create GID {gid}"
                    ));
                }
                return Ok(());
            }
            if !free {
                log_info!("Suggested group ID {gid} for {name} already used.");
                found = None;
            }
        }
        // That of the user
        found = found.or_else(|| i.uid.filter(|uid| self.gid_is_ok(*uid, name, true)));
        // That of the file
        if found.is_none()
            && let Some(candidate) = self.gid_from_file(&i)
        {
            if !self.in_range(candidate) {
                log_debug!("Group ID {candidate} of file not suitable for {name}.");
            } else if self.gid_is_ok(candidate, name, true) {
                found = Some(candidate);
            } else {
                log_debug!("Group ID {candidate} of file for {name} already used.");
            }
        }
        let gid = match found {
            Some(gid) => gid,
            None => self
                .find_free(|c, gid| c.gid_is_ok(gid, name, true))
                .inspect_err(|e| {
                    log_error_errno_field!(e, "No free group ID available for {name}.");
                })?,
        };

        self.items[n].gid = Some(gid);
        if self.todo_gids.contains_key(&gid) {
            return Err(log_error_errno_field!(
                Errno::EEXIST,
                "Requested group {name} with GID {gid} to be created is duplicated or conflicts with another user."
            ));
        }
        self.todo_gids.insert(gid, n);
        self.items[n].todo_group = true;
        log_info!("Creating group '{name}' with GID {gid}.");
        Ok(())
    }

    fn process_item(&mut self, n: usize) -> Result {
        let i = &self.items[n];
        if i.type_ == ItemType::AddGroup {
            return self.add_group(n);
        }

        // The group may be another line, or that of another user.
        let mut j = None;
        if i.gid.is_none() {
            j = self.groups.get(i.group_name.as_ref().unwrap_or(&i.name));
            if j.is_none()
                && let Some(group_name) = &i.group_name
            {
                j = self.users.get(group_name);
            }
        }
        if let Some(j) = j.map(|j| &self.items[*j]).filter(|j| j.todo_group) {
            let gid = j.gid;
            self.items[n].gid = gid;
            self.items[n].id_set_strict = true;
        } else if let Some(group_name) = &i.group_name {
            let gid = self.get_gid_by_name(group_name).ok_or_else(|| {
                log_error_errno_field!(Errno::ENOENT, "Group {group_name} not found.")
            })?;
            self.items[n].gid = Some(gid);
            self.items[n].id_set_strict = true;
        } else {
            self.add_group(n)?;
        }
        self.add_user(n)
    }

    /// Users and groups that are only mentioned in lines of type m.
    fn add_implicit(&mut self) {
        for (g, l) in &self.members {
            for m in l {
                if !self.users.contains_key(m) {
                    log_debug!("Adding implicit user '{m}' due to m line");
                    self.users.insert(m.clone(), self.items.len());
                    self.items.push(Item::new(ItemType::AddUser, m));
                }
            }
            if !self.users.contains_key(g) && !self.groups.contains_key(g) {
                log_debug!("Adding implicit group '{g}' due to m line");
                self.groups.insert(g.clone(), self.items.len());
                self.items.push(Item::new(ItemType::AddGroup, g));
            }
        }
    }

    fn read_config_file(&mut self, name: &str, ignore_enoent: bool) -> Result {
        let root = self.args.root.clone();
        let mut parse = |fname: &str, line: u32, buffer: &str, _: Option<&mut bool>| {
            parse_line(self, fname, line, buffer)
        };
        conf_file_read(
            root.as_deref(),
            &conf_paths("sysusers.d"),
            name,
            &mut parse,
            ignore_enoent,
            None,
        )
        .map(drop)
    }

    fn parse_arguments(&mut self) -> Result {
        for (arg, pos) in self.args.config.clone().iter().zip(1..) {
            if self.args.inline {
                parse_line(self, "(argument)", pos, arg)?;
            } else {
                self.read_config_file(arg, false)?;
            }
        }
        Ok(())
    }

    fn read_config_files(&mut self) -> Result {
        let dirs = conf_paths("sysusers.d");
        let (files, p) =
            conf_files_list_with_replacement(self.root(), &dirs, self.args.replace.as_deref())?;
        for f in files {
            if p.as_ref().is_some_and(|p| path_equal(&f, p)) {
                log_debug!(
                    "Parsing arguments at position \"{f}\"{}",
                    glyph(Glyph::Ellipsis)
                );
                self.parse_arguments()?;
            } else {
                log_debug!("Reading config file \"{f}\"{}", glyph(Glyph::Ellipsis));
                // Whatever is wrong with it has been logged.
                let _ = self.read_config_file(&f, true);
            }
        }
        Ok(())
    }

    fn read_credential_lines(&mut self) -> Result {
        let d = match get_credentials_dir() {
            Ok(d) => d,
            Err(Errno::ENXIO) => return Ok(()),
            Err(e) => return Err(log_error_errno!(e, "Failed to get credentials directory")),
        };
        let _ = self.read_config_file(&path_join(&[&d, "sysusers.extra"]), true);
        Ok(())
    }
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };
    log_setup();

    if args.cat_flags != CatFlags::CONFIG_OFF {
        return cat_config(&args).map(|()| 0);
    }
    if should_bypass("SYSTEMD_SYSUSERS") {
        return Ok(0);
    }
    umask(Mode::from_bits_truncate(0o022));
    mac_init()?;

    let mut c = Context::new(args);
    let mut _loop_device = None;
    if let Some(image) = &c.args.image {
        let flags = DissectImageFlags::GENERIC_ROOT
            | DissectImageFlags::REQUIRE_ROOT
            | DissectImageFlags::VALIDATE_OS
            | DissectImageFlags::RELAX_VAR_CHECK
            | DissectImageFlags::FSCK
            | DissectImageFlags::GROWFS
            | DissectImageFlags::ALLOW_USERSPACE_VERITY;
        let (mounted_dir, _, device) =
            mount_image_privately_interactively(image, c.args.image_policy.as_ref(), flags)?;
        c.args.root = Some(mounted_dir);
        _loop_device = Some(device);
    }
    let root = c.args.root.as_deref();
    c.label_context = mac_label_context_new(root).map_err(|e| {
        let root = root.unwrap_or_default();
        log_error_errno!(e, "Failed to initialize label context for root '{root}'")
    })?;

    // Accounts of an image are of no interest to the audit log of this system.
    if c.args.root.is_none() {
        c.audit_fd = open_audit_fd_or_warn().ok();
    }

    // Files on the command line are the whole configuration, unless --replace= says where they belong.
    if c.args.replace.is_some() || c.args.config.is_empty() {
        c.read_config_files()?;
    } else {
        c.parse_arguments()?;
    }
    c.read_credential_lines()?;

    // nss-systemd makes up root and nobody if they are missing, which would keep us from adding them.
    // SAFETY: we have a single thread.
    unsafe { std::env::set_var("SYSTEMD_NSS_BYPASS_SYNTHETIC", "1") };

    if c.uid_range.is_none() {
        let defs = read_login_defs(None, c.root()).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to read {}/etc/login.defs",
                c.root().unwrap_or("")
            )
        })?;
        c.login_defs = Some(defs);
        let (begin, end) = (
            defs.system_alloc_uid_min,
            SYSTEM_UID_MAX
                .min(defs.system_uid_max)
                .min(defs.system_gid_max),
        );
        let mut range = UidRange::default();
        if begin < end {
            uid_range_add(&mut range, begin, end - begin + 1)?;
        }
        c.uid_range = Some(range).filter(|r| !uid_range_is_empty(r));
    }

    c.add_implicit();

    let _lock = if c.args.dry_run {
        None
    } else {
        Some(
            take_etc_passwd_lock(c.root())
                .map_err(|e| log_error_errno!(e, "Failed to take /etc/passwd lock"))?,
        )
    };

    c.passwd = Database::load(c.root(), "/etc/passwd", |f| {
        Ok(fgetpwent_sane(f)?.map(|p| (p.name, p.uid)))
    })
    .map_err(|e| log_error_errno!(e, "Failed to load user database"))?;
    c.group = Database::load(c.root(), "/etc/group", |f| {
        Ok(fgetgrent_sane(f)?.map(|g| (g.name, g.gid)))
    })
    .map_err(|e| log_error_errno!(e, "Failed to read group database"))?;

    // Whatever cannot be created has been logged, and does not keep the others from it.
    let items: Vec<usize> = c.groups.values().chain(c.users.values()).copied().collect();
    for n in items {
        let _ = c.process_item(n);
    }
    c.write_files().map(|()| 0)
}

fn main() -> ExitCode {
    main_function(run)
}
