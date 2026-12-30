//! The files that say which modules a service has, from `pam_handlers.c`, `pam_misc.c`, `pam_line.c` and `pam_tokens.h`.

use std::cell::Cell;
use std::ffi::{CString, c_int};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use sd_basic::log::LOG_ERR;
use sd_basic::pam_util::*;

use crate::handle::Handle;
use crate::module::Module;

/// `PAM_SUBSTACK_MAX_LEVEL`: how deep files may include each other.
pub(crate) const MAX_LEVEL: usize = 16;
/// `_PAM_RETURN_VALUES`
pub(crate) const RETURN_VALUES: usize = 32;
const DEFAULT_SERVICE: &str = "other";
const UNKNOWN_MODULE: &[u8] = b"<*unknown module*>";

/// What to do after a module has returned something. The number of a jump is positive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Ignore,
    Ok,
    Done,
    Bad,
    Die,
    Reset,
    Jump(u32),
}

pub(crate) type Actions = [Option<Action>; RETURN_VALUES];

const ACTIONS: [(&[u8], Action); 6] = [
    (b"ignore", Action::Ignore),
    (b"ok", Action::Ok),
    (b"done", Action::Done),
    (b"bad", Action::Bad),
    (b"die", Action::Die),
    (b"reset", Action::Reset),
];

/// The names of the codes, `default` last.
pub(crate) const RETURNS: [&str; RETURN_VALUES + 1] = [
    "success",
    "open_err",
    "symbol_err",
    "service_err",
    "system_err",
    "buf_err",
    "perm_denied",
    "auth_err",
    "cred_insufficient",
    "authinfo_unavail",
    "user_unknown",
    "maxtries",
    "new_authtok_reqd",
    "acct_expired",
    "session_err",
    "cred_unavail",
    "cred_expired",
    "cred_err",
    "no_module_data",
    "conv_err",
    "authtok_err",
    "authtok_recover_err",
    "authtok_lock_busy",
    "authtok_disable_aging",
    "try_again",
    "ignore",
    "abort",
    "authtok_expired",
    "module_unknown",
    "bad_item",
    "conv_again",
    "incomplete",
    "default",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Auth,
    Session,
    Account,
    Password,
}

/// `PAM_HT_*`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HandlerType {
    Module,
    /// One that nobody misses, which has a `-` in front.
    SilentModule,
    MustFail,
    Substack,
}

/// A line of the configuration.
pub(crate) struct Entry {
    pub handler: HandlerType,
    pub level: usize,
    pub actions: Actions,
    pub module: Option<Rc<Module>>,
    /// The name of the module for logs, without directory and suffix.
    pub name: CString,
    pub args: Vec<CString>,
    /// What the module returned when the session was opened, which decides how it is closed.
    pub cached: Cell<Option<c_int>>,
}

/// The entries for one service.
#[derive(Default)]
pub(crate) struct Service {
    pub auth: Vec<Rc<Entry>>,
    pub session: Vec<Rc<Entry>>,
    pub account: Vec<Rc<Entry>>,
    pub password: Vec<Rc<Entry>>,
}

impl Service {
    fn entries(&mut self, kind: Kind) -> &mut Vec<Rc<Entry>> {
        match kind {
            Kind::Auth => &mut self.auth,
            Kind::Session => &mut self.session,
            Kind::Account => &mut self.account,
            Kind::Password => &mut self.password,
        }
    }
}

#[derive(Default)]
pub(crate) struct Services {
    pub conf: Service,
    /// Where the service itself has nothing.
    pub other: Service,
}

#[cfg(libc_in_rust)]
impl Services {
    pub fn has_foreign(&self) -> bool {
        let all = [&self.conf, &self.other].map(|s| [&s.auth, &s.session, &s.account, &s.password]);
        all.iter().flatten().any(|entries| {
            entries.iter().any(|e| {
                e.module
                    .as_ref()
                    .is_some_and(|m| matches!(**m, Module::Foreign))
            })
        })
    }
}

const fn is_blank(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n')
}

/// `isspace()` in the C locale.
const fn is_space(c: u8) -> bool {
    c.is_ascii_whitespace() || c == 0x0b
}

/// Everything up to the first NUL byte, which ends a string in C.
fn c_bytes(b: &[u8]) -> &[u8] {
    b.split(|c| *c == 0).next().unwrap_or_default()
}

/// `_pam_tokenize()`: the next word, or what is between `[` and the next `]`, in which `\]` stands for `]`.
fn tokenize<'a>(rest: &mut Option<&'a [u8]>) -> Option<std::borrow::Cow<'a, [u8]>> {
    let from = (*rest)?;
    let start = from.iter().position(|c| !is_blank(*c));
    let Some(from) = start.map(|i| &from[i..]) else {
        *rest = None;
        return None;
    };
    let (token, end) = if let Some(inner) = from.strip_prefix(b"[") {
        let mut token = Vec::new();
        let mut i = 0;
        while i < inner.len() && inner[i] != b']' {
            if inner[i..].starts_with(b"\\]") {
                i += 1;
            }
            token.push(inner[i]);
            i += 1;
        }
        (token.into(), i + 1)
    } else {
        let end = from.iter().position(|c| is_blank(*c)).unwrap_or(from.len());
        (from[..end].into(), end)
    };
    // Without the character that ended the word.
    *rest = from.get(end + 1..).filter(|r| !r.is_empty());
    Some(token)
}

/// `_pam_line_assemble()`: lines without comments, those that end in a backslash together with the next one. An error is a file that ends within
/// such a line.
pub(crate) struct Lines<'a> {
    rest: &'a [u8],
    /// Stands in for the backslash.
    blank: Option<u8>,
}

impl<'a> Lines<'a> {
    pub(crate) fn new(contents: &'a [u8], blank: Option<u8>) -> Self {
        Self {
            rest: contents,
            blank,
        }
    }

    pub(crate) fn next(&mut self) -> Result<Option<Vec<u8>>, c_int> {
        let mut assembled = Vec::new();
        let mut continued = false;
        while !self.rest.is_empty() {
            let n = self
                .rest
                .iter()
                .position(|c| *c == b'\n')
                .map_or(self.rest.len(), |n| n + 1);
            let (line, rest) = self.rest.split_at(n);
            self.rest = rest;

            // The first byte counts in C even if there is nothing but blanks.
            let last = line.iter().rposition(|c| !is_blank(*c)).unwrap_or(0);
            let escaped = line[last] == b'\\';
            let mut text = line.to_vec();
            if escaped {
                text.truncate(last);
                text.extend(self.blank);
            }
            let comment = c_bytes(&text).iter().position(|c| *c == b'#');
            let text = &text[..comment.unwrap_or(text.len())];
            let start = text.iter().position(|c| !matches!(c, b' ' | b'\t'));
            let text = start.map_or(&[][..], |i| &text[i..]);

            if escaped && comment.is_none() {
                assembled.extend_from_slice(text);
                continued = true;
                continue;
            }
            if !assembled.is_empty() || !matches!(text.first(), None | Some(b'\n' | 0)) {
                assembled.extend_from_slice(text);
            }
            if !c_bytes(&assembled).is_empty() {
                assembled.truncate(c_bytes(&assembled).len());
                return Ok(Some(assembled));
            }
            assembled.clear();
            continued = false;
        }
        if continued { Err(PAM_ABORT) } else { Ok(None) }
    }
}

/// `_pam_set_default_control()`
fn set_default(actions: &mut Actions, action: Action) {
    for a in actions {
        a.get_or_insert(action);
    }
}

fn skip_spaces(s: &[u8]) -> &[u8] {
    &s[s.iter().take_while(|c| is_space(**c)).count()..]
}

/// `_pam_parse_control()`: `[code=action ...]`. After a mistake everything is bad.
fn parse_control(actions: &mut Actions, control: &[u8]) -> Result<(), String> {
    let mut rest = control;
    let r = (|| {
        loop {
            rest = skip_spaces(rest);
            if rest.is_empty() {
                return Ok(());
            }
            let known = RETURNS
                .iter()
                .enumerate()
                .find_map(|(i, name)| Some((i, rest.strip_prefix(name.as_bytes())?)));
            let Some((code, after)) = known else {
                return Err("expecting return value");
            };
            rest = after;
            if rest.is_empty() {
                return Err("expecting return value");
            }
            let after = skip_spaces(rest);
            let found = after.first();
            // C is past this character even if it is another one.
            rest = after.get(1..).unwrap_or_default();
            if found != Some(&b'=') {
                return Err("expecting '='");
            }
            rest = skip_spaces(rest);
            if rest.is_empty() {
                return Err("expecting action");
            }

            let known = ACTIONS
                .iter()
                .find_map(|(name, action)| Some((*action, rest.strip_prefix(*name)?)));
            let action = if let Some((action, after)) = known {
                rest = after;
                action
            } else {
                if !rest[0].is_ascii_digit() {
                    return Err("expecting jump number");
                }
                let mut n: i32 = 0;
                while let Some(d) = rest.first().filter(|c| c.is_ascii_digit()) {
                    let next = n
                        .checked_mul(10)
                        .and_then(|n| n.checked_add(i32::from(d - b'0')));
                    n = next.ok_or("expecting smaller jump number")?;
                    rest = &rest[1..];
                }
                match u32::try_from(n) {
                    Ok(n @ 1..) => Action::Jump(n),
                    _ => return Err("expecting non-zero"),
                }
            };
            match actions.get_mut(code) {
                Some(a) => *a = Some(action),
                None => set_default(actions, action),
            }
        }
    })();
    r.map_err(|error| {
        *actions = [Some(Action::Bad); RETURN_VALUES];
        format!("pam_parse: {error}; [...{}]", String::from_utf8_lossy(rest))
    })
}

/// `extract_modulename()`: there has to be one, and it must not be "?", which would confuse whoever reads the audit log.
fn module_name(path: &[u8]) -> Option<CString> {
    let name = path.rsplit(|c| *c == b'/').next()?;
    let name = match name.iter().rposition(|c| *c == b'.') {
        Some(dot) => &name[..dot],
        None => name,
    };
    if matches!(name, b"" | b"?") {
        return None;
    }
    CString::new(name).ok()
}

struct Reader<'a> {
    handle: &'a Handle,
    modules: Vec<(Vec<u8>, Rc<Module>)>,
    services: Services,
}

impl Reader<'_> {
    fn log(&self, message: &str) {
        self.handle.log(LOG_ERR, message);
    }

    /// `_pam_add_handler()`, for all functions that the kind of module has. Modules are loaded once.
    fn add(
        &mut self,
        kind: Kind,
        other: bool,
        mut entry: Entry,
        path: Option<&[u8]>,
    ) -> Result<(), c_int> {
        if let Some(path) = path
            && matches!(
                entry.handler,
                HandlerType::Module | HandlerType::SilentModule
            )
        {
            let mut full = Vec::new();
            if !path.starts_with(b"/") {
                full.extend_from_slice(self.handle.directories.modules.as_os_str().as_bytes());
                full.push(b'/');
            }
            full.extend_from_slice(path);
            let known = self.modules.iter().find(|(p, _)| *p == full);
            let module = if let Some((_, m)) = known {
                Rc::clone(m)
            } else {
                let silent = entry.handler == HandlerType::SilentModule;
                let m = Rc::new(Module::load(self.handle, &full, silent));
                self.modules.push((full, Rc::clone(&m)));
                m
            };
            for symbol in module.missing(kind) {
                self.log(&format!("unable to resolve symbol: {symbol}"));
            }
            entry.module = Some(module);
        }
        entry.name = module_name(path.unwrap_or(UNKNOWN_MODULE)).ok_or(PAM_ABORT)?;
        let service = if other {
            &mut self.services.other
        } else {
            &mut self.services.conf
        };
        service.entries(kind).push(Rc::new(entry));
        Ok(())
    }

    /// `_pam_parse_conf_file()`. `known_service` is `None` for a file that has a column for it, `requested` the kind of the line that includes it.
    fn parse(
        &mut self,
        contents: &[u8],
        known_service: Option<&[u8]>,
        requested: Option<Kind>,
        include_level: usize,
        stack_level: usize,
    ) -> Result<(), c_int> {
        let mut lines = Lines::new(contents, Some(b' '));
        while let Some(line) = lines.next()? {
            let mut rest = Some(&line[..]);
            let service = match known_service {
                Some(s) => s.into(),
                // C has no check for an empty line here.
                None => tokenize(&mut rest).ok_or(PAM_ABORT)?,
            };
            let other = service.eq_ignore_ascii_case(DEFAULT_SERVICE.as_bytes());
            if other || self.handle.is_service(&service) {
                self.parse_line(rest, &service, other, requested, include_level, stack_level)?;
            }
        }
        Ok(())
    }

    fn parse_line(
        &mut self,
        mut rest: Option<&[u8]>,
        service: &[u8],
        other: bool,
        requested: Option<Kind>,
        include_level: usize,
        stack_level: usize,
    ) -> Result<(), c_int> {
        let shown = String::from_utf8_lossy(service);
        let mut handler = HandlerType::Module;
        // A line that makes no sense stays there, and fails when its turn comes.
        let mistake = requested.unwrap_or(Kind::Auth);
        let kind = match tokenize(&mut rest) {
            None => {
                self.log(&format!("({shown}) empty module type"));
                handler = HandlerType::MustFail;
                mistake
            }
            Some(token) => {
                let token = match token.strip_prefix(b"-") {
                    Some(t) => {
                        handler = HandlerType::SilentModule;
                        t
                    }
                    None => &token[..],
                };
                match &token.to_ascii_lowercase()[..] {
                    b"auth" => Kind::Auth,
                    b"session" => Kind::Session,
                    b"account" => Kind::Account,
                    b"password" => Kind::Password,
                    _ => {
                        self.log(&format!(
                            "({shown}) illegal module type: {}",
                            String::from_utf8_lossy(token)
                        ));
                        handler = HandlerType::MustFail;
                        mistake
                    }
                }
            }
        };
        if requested.is_some_and(|r| r != kind) {
            return Ok(());
        }

        let mut actions: Actions = [None; RETURN_VALUES];
        let mut set = |ok, default| {
            for code in [PAM_SUCCESS, PAM_NEW_AUTHTOK_REQD] {
                actions[code as usize] = Some(ok);
            }
            if default != Action::Ignore {
                actions[PAM_IGNORE as usize] = Some(Action::Ignore);
            }
            set_default(&mut actions, default);
        };
        // Whether the lines of another file belong here, and whether they are a stack of their own.
        let mut include = None;
        match tokenize(&mut rest) {
            None => {
                self.log(&format!("({shown}) no control flag supplied"));
                set_default(&mut actions, Action::Bad);
                handler = HandlerType::MustFail;
            }
            Some(control) => match &control.to_ascii_lowercase()[..] {
                b"required" => set(Action::Ok, Action::Bad),
                b"requisite" => set(Action::Ok, Action::Die),
                b"optional" => set(Action::Ok, Action::Ignore),
                b"sufficient" => set(Action::Done, Action::Ignore),
                b"include" => include = Some(false),
                b"substack" => include = Some(true),
                _ => {
                    if let Err(e) = parse_control(&mut actions, &control) {
                        crate::handle::log_without_handle(LOG_ERR, &e);
                    }
                    set_default(&mut actions, Action::Bad);
                }
            },
        }

        let entry = |handler, actions, args| Entry {
            handler,
            level: stack_level,
            actions,
            module: None,
            name: CString::default(),
            args,
            cached: Cell::new(None),
        };
        let path = tokenize(&mut rest);
        if let Some(substack) = include {
            let name = path.as_deref();
            if substack {
                let e = entry(HandlerType::Substack, actions, Vec::new());
                self.add(kind, other, e, name).inspect_err(|_| {
                    self.handle
                        .log(LOG_ERR, &format!("error adding substack {}", or_null(name)));
                })?;
            }
            let level = stack_level + usize::from(substack);
            if self
                .load(name, service, kind, include_level + 1, level)
                .is_ok()
            {
                return Ok(());
            }
            set_default(&mut actions, Action::Bad);
            return self.add_or_log(
                kind,
                other,
                entry(HandlerType::MustFail, actions, Vec::new()),
                None,
            );
        }

        if path.is_none() {
            self.log(&format!("({shown}) no module name supplied"));
            handler = HandlerType::MustFail;
        }
        let mut args = Vec::new();
        while let Some(arg) = tokenize(&mut rest) {
            args.push(CString::new(arg).map_err(|_nul| PAM_ABORT)?);
        }
        self.add_or_log(kind, other, entry(handler, actions, args), path.as_deref())
    }

    fn add_or_log(
        &mut self,
        kind: Kind,
        other: bool,
        entry: Entry,
        path: Option<&[u8]>,
    ) -> Result<(), c_int> {
        self.add(kind, other, entry, path)
            .inspect_err(|_| self.log(&format!("error loading {}", or_null(path))))
    }

    /// `_pam_load_conf_file()`: a file that another one includes.
    fn load(
        &mut self,
        name: Option<&[u8]>,
        service: &[u8],
        kind: Kind,
        include_level: usize,
        stack_level: usize,
    ) -> Result<(), c_int> {
        if include_level >= MAX_LEVEL {
            self.log("maximum level of inclusions reached");
            return Err(PAM_ABORT);
        }
        let Some(name) = name else {
            self.log(&format!(
                "({}) no config name supplied",
                String::from_utf8_lossy(service)
            ));
            return Err(PAM_ABORT);
        };
        let Some((path, contents)) = self.open(name) else {
            self.log(&format!(
                "_pam_load_conf_file: unable to open config for {}",
                String::from_utf8_lossy(name)
            ));
            return Err(PAM_ABORT);
        };
        let r = contents
            .and_then(|c| self.parse(&c, Some(service), Some(kind), include_level, stack_level));
        r.inspect_err(|e| {
            self.log(&format!(
                "_pam_load_conf_file: error reading {}: {}",
                path.display(),
                crate::handle::strerror(*e)
            ));
        })
    }

    /// `_pam_open_config_file()`: the first file of that name, `None` if there is none that can be opened. Unlike libpam, for which an error in
    /// reading is the end of the file, we say so.
    fn open(&self, name: &[u8]) -> Option<(PathBuf, Result<Vec<u8>, c_int>)> {
        let name = Path::new(std::ffi::OsStr::from_bytes(name));
        let candidates: Vec<PathBuf> = if name.is_absolute() {
            vec![name.to_owned()]
        } else {
            let join = |d: &PathBuf| {
                let mut p = d.clone().into_os_string();
                p.push("/");
                p.push(name);
                PathBuf::from(p)
            };
            self.handle
                .directories
                .configuration
                .iter()
                .map(join)
                .collect()
        };
        candidates.into_iter().find_map(|path| {
            let mut file = std::fs::File::open(&path).ok()?;
            let mut contents = Vec::new();
            let r = std::io::Read::read_to_end(&mut file, &mut contents);
            Some((path, r.map(|_n| contents).map_err(|_e| PAM_ABORT)))
        })
    }

    /// The file of a service, which has to be good if there is one. `false` if there is none.
    fn read_service(&mut self, service: &[u8]) -> Result<bool, c_int> {
        let Some((path, contents)) = self.open(service) else {
            return Ok(false);
        };
        contents
            .and_then(|c| self.parse(&c, Some(service), None, 0, 0))
            .inspect_err(|e| {
                self.log(&format!(
                    "_pam_init_handlers: error reading {}",
                    path.display()
                ));
                self.log(&format!(
                    "_pam_init_handlers: [{}]",
                    crate::handle::strerror(*e)
                ));
            })?;
        Ok(true)
    }

    fn read(&mut self) -> Result<(), c_int> {
        let d = &self.handle.directories;
        let Some(file) = d
            .file
            .as_ref()
            .filter(|_| !d.configuration.iter().any(|d| d.is_dir()))
        else {
            let service = self.handle.service_name();
            let mut found = self.read_service(&service)?;
            match self.read_service(DEFAULT_SERVICE.as_bytes())? {
                true => found = true,
                false => self.log(&format!(
                    "_pam_init_handlers: no default config {DEFAULT_SERVICE}"
                )),
            }
            return if found { Ok(()) } else { Err(PAM_ABORT) };
        };
        match std::fs::read(file) {
            Ok(contents) => self.parse(&contents, None, None, 0, 0),
            Err(_) => {
                self.log(&format!(
                    "_pam_init_handlers: could not open {}",
                    file.display()
                ));
                Err(NOT_LOGGED)
            }
        }
    }
}

/// Stands for `PAM_ABORT` without one more message about it.
const NOT_LOGGED: c_int = -1;

fn or_null(name: Option<&[u8]>) -> std::borrow::Cow<'_, str> {
    name.map_or("(null)".into(), String::from_utf8_lossy)
}

/// `_pam_init_handlers()`
pub(crate) fn read(handle: &Handle) -> Result<Services, c_int> {
    let mut r = Reader {
        handle,
        modules: Vec::new(),
        services: Services::default(),
    };
    match r.read() {
        Ok(()) => Ok(r.services),
        Err(e) => {
            if e != NOT_LOGGED {
                r.log("error reading PAM configuration file");
            }
            Err(PAM_ABORT)
        }
    }
}
