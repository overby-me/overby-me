//! The syntax of sysusers.d(5).

use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::errno::errno_is_resource;
use sd_basic::extract_word::{ExtractFlags, extract_many_words};
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_WARNING, SyntaxLocation};
use sd_basic::path_util::{path_equal, path_is_absolute, path_simplify};
use sd_basic::specifier::{specifier_printf, system_and_tmp_specifier_table};
use sd_basic::string_util::{empty_or_dash, split_pair};
use sd_basic::uid_range::{UidRange, uid_range_add_str};
use sd_basic::user_util::{
    ValidUserFlags, is_nologin_shell, parse_gid, parse_uid, valid_gecos, valid_home, valid_shell,
    valid_user_group_name,
};
use sd_basic::{
    Errno, Result, log_full_errno, log_syntax, log_syntax_errno, log_syntax_errno_field,
};

use crate::files::pick_shell;
use crate::{Context, Item, ItemType};

const NAME_MAX: usize = 255;
const PATH_MAX: usize = libc::PATH_MAX as usize;
const LONG_LINE_MAX: usize = 1024 * 1024;

fn at<'a>(location: Option<(&'a str, u32)>) -> SyntaxLocation<'a> {
    SyntaxLocation {
        unit: None,
        config_file: location.map(|l| l.0),
        config_line: location.map_or(0, |l| l.1),
    }
}

fn chase_shell(root: Option<&str>, shell: &str) -> Result<Option<String>> {
    match chase(
        shell,
        root,
        ChaseFlags::PREFIX_ROOT | ChaseFlags::NONEXISTENT,
    ) {
        Ok(c) => Ok(Some(c.path)),
        Err(e) => {
            let fatal = errno_is_resource(e);
            let slash = if root.is_some() { "/" } else { "" };
            log_full_errno!(
                if fatal { LOG_ERR } else { LOG_DEBUG },
                e,
                "Failed to look up path '{}{slash}{shell}'",
                root.unwrap_or("")
            );
            if fatal { Err(e) } else { Ok(None) }
        }
    }
}

/// Whether both lines have the same effect.
fn item_equivalent(root: Option<&str>, a: &Item, b: &Item) -> Result<bool> {
    let location = a.location.as_ref().map(|(f, l)| (f.as_str(), *l));
    let differ = |what: std::fmt::Arguments| {
        log_syntax!(
            at(location),
            LOG_DEBUG,
            "Item not equivalent because {what}"
        );
        Ok(false)
    };
    let or_unset = |s: &Option<String>| s.clone().unwrap_or_else(|| "(unset)".into());
    let or_empty = |s: &Option<String>| s.clone().unwrap_or_default();
    let id = |id: Option<u32>| id.map_or_else(|| "(unset)".into(), |id| id.to_string());

    if a.uid_path != b.uid_path {
        return differ(format_args!(
            "UID paths differ ({} vs. {})",
            or_unset(&a.uid_path),
            or_unset(&b.uid_path)
        ));
    }
    if a.gid_path != b.gid_path {
        return differ(format_args!(
            "GID paths differ ({} vs. {})",
            or_unset(&a.gid_path),
            or_unset(&b.gid_path)
        ));
    }
    if a.description != b.description {
        return differ(format_args!(
            "descriptions differ ('{}' vs. '{}')",
            or_empty(&a.description),
            or_empty(&b.description)
        ));
    }
    if a.uid != b.uid {
        return differ(format_args!(
            "UIDs differ ({} vs. {})",
            id(a.uid),
            id(b.uid)
        ));
    }
    if a.gid != b.gid {
        return differ(format_args!(
            "GIDs differ ({} vs. {})",
            id(a.gid),
            id(b.gid)
        ));
    }
    if a.home != b.home {
        return differ(format_args!(
            "home directories differ ('{}' vs. '{}')",
            or_empty(&a.description),
            or_empty(&b.description)
        ));
    }

    // Shells that keep people from logging in are all the same, and there may be symlinks.
    if let (Some(a_shell), Some(b_shell)) = (pick_shell(root, a), pick_shell(root, b))
        && !path_equal(&a_shell, &b_shell)
        && !(is_nologin_shell(&a_shell) && is_nologin_shell(&b_shell))
    {
        let (Some(pa), Some(pb)) = (chase_shell(root, &a_shell)?, chase_shell(root, &b_shell)?)
        else {
            return Ok(false);
        };
        if !path_equal(&pa, &pb) {
            return differ(format_args!("shells differ ('{pa}' vs. '{pb}')"));
        }
    }
    Ok(true)
}

/// Logs at the position and returns the error, which is not explained.
macro_rules! refuse {
    ($at:expr, $errno:expr, $($arg:tt)+) => {{
        log_syntax!($at, LOG_ERR, $($arg)+);
        return Err($errno);
    }};
}

#[expect(
    clippy::too_many_lines,
    reason = "the checks have to be in the order of C's parse_line(), which decides about the error"
)]
pub fn parse_line(c: &mut Context, fname: &str, line: u32, buffer: &str) -> Result {
    let location = Some((fname, line));

    let mut rest = Some(buffer);
    let words = match extract_many_words::<6>(&mut rest, None, ExtractFlags::UNQUOTE) {
        Ok(words) => words,
        Err(e) => {
            return Err(log_syntax_errno_field!(
                at(location),
                LOG_ERR,
                e,
                "Syntax error."
            ));
        }
    };
    let [Some(action), Some(name), id, description, home, shell] = words else {
        refuse!(
            at(location),
            Errno::EINVAL,
            "Missing action and name columns."
        );
    };
    if rest.is_some_and(|r| !r.is_empty()) {
        refuse!(at(location), Errno::EINVAL, "Trailing garbage.");
    }

    let Some(type_) = action.bytes().next().map(char::from) else {
        refuse!(at(location), Errno::EBADMSG, "Empty command specification.");
    };
    // The type is one byte, so what follows it can be the rest of a character.
    let locked = match action.get(1..) {
        Some("") => false,
        Some("!") => true,
        _ => refuse!(
            at(location),
            Errno::EBADMSG,
            "Unknown modifiers in command '{action}'."
        ),
    };
    if !matches!(type_, 'u' | 'g' | 'm' | 'r') {
        refuse!(
            at(location),
            Errno::EBADMSG,
            "Unknown command type '{type_}'."
        );
    }

    let root = c.args.root.clone();
    let table = system_and_tmp_specifier_table::<()>();
    let resolve = |field: &Option<String>, max: usize, shown: &str| {
        let Some(field) = field else { return Ok(None) };
        specifier_printf(field, max, &table, root.as_deref(), &())
            .map(Some)
            .map_err(|e| {
                log_syntax_errno!(
                    at(location),
                    LOG_ERR,
                    e,
                    "Failed to replace specifiers in '{shown}'"
                )
            })
    };
    let set = |s: Option<String>| s.filter(|s| !empty_or_dash(s));
    let shown = |s: &Option<String>| s.clone().unwrap_or_else(|| "(null)".into());

    let name = set(Some(name));
    let resolved_name = resolve(&name, NAME_MAX, &shown(&name))?;
    if let Some(n) = resolved_name
        .as_ref()
        .filter(|n| !valid_user_group_name(n, ValidUserFlags::empty()))
    {
        refuse!(
            at(location),
            Errno::EINVAL,
            "'{n}' is not a valid user or group name."
        );
    }

    let id = set(id);
    let resolved_id = resolve(&id, PATH_MAX - 1, &shown(&name))?;

    let description = set(description);
    let resolved_description = resolve(&description, LONG_LINE_MAX, &shown(&description))?;
    if let Some(d) = resolved_description.as_ref().filter(|d| !valid_gecos(d)) {
        refuse!(
            at(location),
            Errno::EINVAL,
            "'{d}' is not a valid GECOS field."
        );
    }

    let home = set(home);
    let resolved_home = resolve(&home, PATH_MAX - 1, &shown(&home))?.map(|h| path_simplify(&h));
    if let Some(h) = resolved_home.as_ref().filter(|h| !valid_home(h)) {
        refuse!(
            at(location),
            Errno::EINVAL,
            "'{h}' is not a valid home directory field."
        );
    }

    let shell = set(shell);
    let resolved_shell = resolve(&shell, PATH_MAX - 1, &shown(&shell))?.map(|s| path_simplify(&s));
    if let Some(s) = resolved_shell.as_ref().filter(|s| !valid_shell(s)) {
        refuse!(
            at(location),
            Errno::EINVAL,
            "'{s}' is not a valid login shell field."
        );
    }

    // What only users have
    let extra = if description.is_some() {
        Some("GECOS")
    } else if home.is_some() {
        Some("home directory")
    } else {
        shell.as_ref().map(|_| "login shell")
    };

    let mut i = match type_ {
        'r' => {
            if locked {
                refuse!(
                    at(location),
                    Errno::EINVAL,
                    "Flag '!' not permitted on lines of type 'r'."
                );
            }
            if resolved_name.is_some() {
                refuse!(
                    at(location),
                    Errno::EINVAL,
                    "Lines of type 'r' don't take a name field."
                );
            }
            let Some(range) = resolved_id else {
                refuse!(
                    at(location),
                    Errno::EINVAL,
                    "Lines of type 'r' require an ID range in the third field."
                );
            };
            if let Some(extra) = extra {
                refuse!(
                    at(location),
                    Errno::EINVAL,
                    "Lines of type '{type_}' don't take a {extra} field."
                );
            }
            if uid_range_add_str(c.uid_range.get_or_insert_with(UidRange::default), &range).is_err()
            {
                refuse!(at(location), Errno::EINVAL, "Invalid UID range {range}.");
            }
            return Ok(());
        }
        'm' => {
            let Some(user) = resolved_name else {
                refuse!(
                    at(location),
                    Errno::EINVAL,
                    "Lines of type 'm' require a user name in the second field."
                );
            };
            if locked {
                refuse!(
                    at(location),
                    Errno::EINVAL,
                    "Flag '!' not permitted on lines of type 'm'."
                );
            }
            let Some(group) = resolved_id else {
                refuse!(
                    at(location),
                    Errno::EINVAL,
                    "Lines of type 'm' require a group name in the third field."
                );
            };
            if !valid_user_group_name(&group, ValidUserFlags::empty()) {
                refuse!(
                    at(location),
                    Errno::EINVAL,
                    "'{group}' is not a valid user or group name."
                );
            }
            if let Some(extra) = extra {
                refuse!(
                    at(location),
                    Errno::EINVAL,
                    "Lines of type '{type_}' don't take a {extra} field."
                );
            }
            let members = c.members.entry(group).or_default();
            if !members.contains(&user) {
                members.push(user);
            }
            return Ok(());
        }
        'u' => {
            let Some(name) = resolved_name else {
                refuse!(
                    at(location),
                    Errno::EINVAL,
                    "Lines of type 'u' require a user name in the second field."
                );
            };
            let mut i = Item::new(ItemType::AddUser, &name);
            match resolved_id {
                Some(path) if path_is_absolute(&path) => i.uid_path = Some(path_simplify(&path)),
                Some(ids) => {
                    let id = shown(&id);
                    let mut uid = ids.as_str();
                    if let Ok((u, gid)) = split_pair(&ids, ":") {
                        uid = u;
                        match parse_gid(gid) {
                            Ok(gid) => {
                                i.gid = Some(gid);
                                i.id_set_strict = true;
                            }
                            Err(_) if valid_user_group_name(gid, ValidUserFlags::empty()) => {
                                i.group_name = Some(gid.into());
                            }
                            Err(e) => {
                                return Err(log_syntax_errno!(
                                    at(location),
                                    LOG_ERR,
                                    e,
                                    "Failed to parse GID: '{id}'"
                                ));
                            }
                        }
                    }
                    if uid != "-" {
                        let uid = parse_uid(uid).map_err(|e| {
                            log_syntax_errno!(
                                at(location),
                                LOG_ERR,
                                e,
                                "Failed to parse UID: '{id}'"
                            )
                        })?;
                        i.uid = Some(uid);
                    }
                }
                None => {}
            }
            i.description = resolved_description;
            i.home = resolved_home;
            i.shell = resolved_shell;
            i.locked = locked;
            i
        }
        _ => {
            let Some(name) = resolved_name else {
                refuse!(
                    at(location),
                    Errno::EINVAL,
                    "Lines of type 'g' require a user name in the second field."
                );
            };
            if locked {
                refuse!(
                    at(location),
                    Errno::EINVAL,
                    "Flag '!' not permitted on lines of type 'g'."
                );
            }
            if let Some(extra) = extra {
                refuse!(
                    at(location),
                    Errno::EINVAL,
                    "Lines of type '{type_}' don't take a {extra} field."
                );
            }
            let mut i = Item::new(ItemType::AddGroup, &name);
            match resolved_id {
                Some(path) if path_is_absolute(&path) => i.gid_path = Some(path_simplify(&path)),
                Some(gid) => {
                    let gid = parse_gid(&gid).map_err(|e| {
                        log_syntax_errno!(
                            at(location),
                            LOG_ERR,
                            e,
                            "Failed to parse GID: '{}'",
                            shown(&id)
                        )
                    })?;
                    i.gid = Some(gid);
                }
                None => {}
            }
            i
        }
    };
    i.location = Some((fname.into(), line));

    let map = if i.type_ == ItemType::AddUser {
        &mut c.users
    } else {
        &mut c.groups
    };
    if let Some(existing) = map.get(&i.name).map(|n| &c.items[*n]) {
        if !item_equivalent(root.as_deref(), &i, existing)? {
            let whence = existing
                .location
                .as_ref()
                .map(|(f, l)| format!(" in {f}:{l}"))
                .unwrap_or_default();
            log_syntax!(
                at(location),
                LOG_WARNING,
                "Conflict with earlier configuration for {} '{}'{whence}, ignoring line.",
                i.type_.as_str(),
                i.name
            );
        }
        return Ok(());
    }
    map.insert(i.name.clone(), c.items.len());
    c.items.push(i);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Args;

    fn parse(lines: &[&str]) -> (Context, Vec<Result>) {
        let mut c = Context::new(Args::default());
        let r = lines
            .iter()
            .zip(1..)
            .map(|(line, n)| parse_line(&mut c, "test", n, line))
            .collect();
        (c, r)
    }

    #[test]
    fn fields() {
        let (c, r) = parse(&[
            "u! a 5:6 'The user' /home//a /bin/sh",
            "u b -:grp",
            "u c /some//file",
            "g d 7",
            "g e /file",
            "m a d",
            "m a d",
            "m b d",
            "r - 500-900",
            "r - 5",
        ]);
        assert!(r.iter().all(Result::is_ok));
        let i = &c.items[0];
        assert_eq!(
            (i.uid, i.gid, i.id_set_strict, i.locked),
            (Some(5), Some(6), true, true)
        );
        assert_eq!(
            (i.description.as_deref(), i.home.as_deref()),
            (Some("The user"), Some("/home/a"))
        );
        assert_eq!(
            (c.items[1].uid, c.items[1].group_name.as_deref()),
            (None, Some("grp"))
        );
        assert_eq!(c.items[2].uid_path.as_deref(), Some("/some/file"));
        assert_eq!(
            (c.items[3].gid, c.items[4].gid_path.as_deref()),
            (Some(7), Some("/file"))
        );
        assert_eq!(c.members["d"], ["a", "b"]);
        assert_eq!(c.uid_range.unwrap().entries.len(), 2);
    }

    #[test]
    fn invalid_lines() {
        let lines = [
            "u",
            "x foo",
            "u!! foo",
            "uu foo",
            "'' foo",
            "u -",
            "u foo bar",
            "u foo 5:-1",
            "u foo - a:b",
            "u foo - - relative",
            "u foo - - / sh",
            "u foo - - / /bin/sh more",
            "u foo!",
            "g! foo",
            "g foo - description",
            "g foo x",
            "m foo",
            "m! foo bar",
            "m foo bar - /",
            "m foo b/r",
            "r foo 5",
            "r -",
            "r - x",
            "r! - 5",
            "r - 5 - - /bin/sh",
        ];
        let (c, r) = parse(&lines);
        for (line, r) in lines.iter().zip(r) {
            assert!(r.is_err(), "{line}");
        }
        assert!(c.items.is_empty() && c.members.is_empty());
    }

    #[test]
    fn equivalent_lines() {
        let same = |a: &str, b: &str| {
            let (c, _) = parse(&[a]);
            let (d, _) = parse(&[b]);
            item_equivalent(None, &c.items[0], &d.items[0]).unwrap()
        };
        assert!(same("u a 5 x / /bin/true", "u a 5 x / /bin/false"));
        assert!(same("u a 5 x - /usr/sbin/nologin", "u a 5 x"));
        for other in [
            "u a",
            "u a 6 x /",
            "u a 5:5 x /",
            "u a 5 y /",
            "u a 5 x /home",
            "u a 5 x / /bin/x",
        ] {
            assert!(!same("u a 5 x /", other), "{other}");
        }
    }
}
