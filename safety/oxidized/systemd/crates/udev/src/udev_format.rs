//! `src/udev/udev-format.c`: the substitutions in the values of rules.

use sd_basic::errno::errno_is_privilege;
use sd_basic::log::LOG_WARNING;
use sd_basic::parse_util::safe_atou;
use sd_basic::string_util::{NEWLINE, WHITESPACE};
use sd_basic::{Errno, Result, log_debug};
use sd_device::{
    Device, log_device_debug, log_device_full_errno_field, log_device_warning_errno,
    udev_replace_chars, udev_replace_whitespace,
};

use crate::udev_def::{UDEV_NAME_SIZE, UDEV_PATH_SIZE};
use crate::udev_event::UdevEvent;

pub const UDEV_ALLOWED_CHARS_INPUT: &str = "/ $%?,";

#[derive(Clone, Copy, PartialEq, Eq)]
enum FormatSubstitutionType {
    Devnode,
    Attr,
    Env,
    Kernel,
    KernelNumber,
    Driver,
    Devpath,
    Id,
    Major,
    Minor,
    Result,
    Parent,
    Name,
    Links,
    Root,
    Sys,
}

use FormatSubstitutionType as Subst;

const MAP: [(&str, char, FormatSubstitutionType); 18] = [
    ("devnode", 'N', Subst::Devnode),
    // Deprecated.
    ("tempnode", 'N', Subst::Devnode),
    ("attr", 's', Subst::Attr),
    // Deprecated.
    ("sysfs", 's', Subst::Attr),
    ("env", 'E', Subst::Env),
    ("kernel", 'k', Subst::Kernel),
    ("number", 'n', Subst::KernelNumber),
    ("driver", 'd', Subst::Driver),
    ("devpath", 'p', Subst::Devpath),
    ("id", 'b', Subst::Id),
    ("major", 'M', Subst::Major),
    ("minor", 'm', Subst::Minor),
    ("result", 'c', Subst::Result),
    ("parent", 'P', Subst::Parent),
    ("name", 'D', Subst::Name),
    ("links", 'L', Subst::Links),
    ("root", 'r', Subst::Root),
    ("sys", 'S', Subst::Sys),
];

enum Parsed<'a> {
    /// The next character stands for itself.
    Literal,
    Substitution(FormatSubstitutionType, &'a str),
}

/// Looks at the start of `s` and moves it behind a substitution. With `strict` a `$` or `%` that starts none is an
/// error if it is not escaped.
fn get_subst_type<'a>(s: &mut &'a str, strict: bool) -> Result<Parsed<'a>> {
    let found = if let Some(p) = s.strip_prefix('$') {
        if p.starts_with('$') {
            *s = p;
            return Ok(Parsed::Literal);
        }
        MAP.iter()
            .find_map(|(name, _, t)| Some((p.strip_prefix(name)?, *t)))
    } else if let Some(p) = s.strip_prefix('%') {
        if p.starts_with('%') {
            *s = p;
            return Ok(Parsed::Literal);
        }
        MAP.iter()
            .find_map(|(_, fmt, t)| Some((p.strip_prefix(*fmt)?, *t)))
    } else {
        return Ok(Parsed::Literal);
    };
    let Some((mut rest, t)) = found else {
        return if strict {
            Err(Errno::EINVAL)
        } else {
            Ok(Parsed::Literal)
        };
    };

    let mut attr = "";
    if let Some(start) = rest.strip_prefix('{') {
        (attr, rest) = start.split_once('}').ok_or(Errno::EINVAL)?;
        if attr.is_empty() || attr.len() >= UDEV_PATH_SIZE {
            return Err(Errno::EINVAL);
        }
    }
    *s = rest;
    Ok(Parsed::Substitution(t, attr))
}

/// Also returns whether there was a plus at the end.
fn safe_atou_optional_plus(s: &str) -> Result<(u32, bool)> {
    match s.strip_suffix('+') {
        Some(s) => Ok((safe_atou(s)?, true)),
        None => Ok((safe_atou(s)?, false)),
    }
}

/// What is not valid UTF-8 is replaced.
pub(crate) fn into_string(v: Vec<u8>) -> String {
    String::from_utf8(v).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// The attribute as it is, up to a NUL byte and without newlines at the end.
fn sysattr_bytes(dev: &Device, attr: &str) -> Result<Vec<u8>> {
    let mut value = dev.sysattr_value_with_size(attr)?;
    value.truncate(value.iter().position(|b| *b == 0).unwrap_or(value.len()));
    let end = value
        .iter()
        .rposition(|b| !NEWLINE.as_bytes().contains(b))
        .map_or(0, |i| i + 1);
    value.truncate(end);
    Ok(value)
}

pub(crate) fn trim_trailing_whitespace(value: &mut Vec<u8>) {
    let end = value
        .iter()
        .rposition(|b| !WHITESPACE.as_bytes().contains(b))
        .map_or(0, |i| i + 1);
    value.truncate(end);
}

/// Text in a buffer of limited size.
struct Buffer {
    text: Vec<u8>,
    size: usize,
    truncated: bool,
}

impl Buffer {
    fn new(size: usize) -> Self {
        Self {
            text: Vec::new(),
            size,
            truncated: false,
        }
    }

    fn push(&mut self, s: &[u8]) {
        let room = self.size.saturating_sub(self.text.len() + 1);
        self.truncated |= s.len() > room;
        self.text.extend_from_slice(&s[..s.len().min(room)]);
    }
}

/// The part of the program's output that `%c{N}` or `%c{N+}` stands for.
fn part_of_result<'a>(result: &'a str, attr: &str) -> Result<Option<&'a str>> {
    let (index, has_plus) = if attr.is_empty() {
        (0, false)
    } else {
        safe_atou_optional_plus(attr)?
    };
    if index == 0 {
        return Ok(Some(result));
    }
    let is_space = |c: char| WHITESPACE.contains(c);
    let mut p = result.trim_start_matches(is_space);
    for _ in 1..index {
        p = p
            .trim_start_matches(|c| !is_space(c))
            .trim_start_matches(is_space);
        if p.is_empty() {
            return Ok(None);
        }
    }
    Ok(Some(if has_plus {
        p
    } else {
        p.split(is_space).next().unwrap_or(p)
    }))
}

fn without_dev(path: &str) -> &str {
    path.strip_prefix("/dev/").unwrap_or(path)
}

/// Appends to `dest`, which has room for `size` bytes with a NUL.
fn udev_event_subst_format(
    event: &UdevEvent,
    t: FormatSubstitutionType,
    attr: &str,
    size: usize,
) -> Result<Buffer> {
    let dev = &event.dev;
    let mut dest = Buffer::new(size);
    // What a device lacks is replaced by nothing.
    let optional = |r: Result<String>| match r {
        Err(Errno::ENOENT) => Ok(String::new()),
        r => r,
    };
    match t {
        Subst::Devpath => dest.push(dev.devpath().as_bytes()),
        Subst::Kernel => dest.push(dev.sysname()?.as_bytes()),
        Subst::KernelNumber => dest.push(optional(dev.sysnum())?.as_bytes()),
        Subst::Id => {
            if let Some(parent) = &event.dev_parent {
                dest.push(parent.sysname()?.as_bytes());
            }
        }
        Subst::Driver => {
            if let Some(parent) = &event.dev_parent {
                dest.push(optional(parent.driver())?.as_bytes());
            }
        }
        Subst::Major | Subst::Minor => {
            let devnum = match dev.devnum() {
                Err(Errno::ENOENT) => 0,
                r => r?,
            };
            let n = if t == Subst::Major {
                libc::major(devnum)
            } else {
                libc::minor(devnum)
            };
            dest.push(n.to_string().as_bytes());
        }
        Subst::Result => {
            if let Some(result) = &event.program_result {
                match part_of_result(result, attr)? {
                    Some(part) => dest.push(part.as_bytes()),
                    None => log_device_debug!(dev, "requested part of result string not found"),
                }
            }
        }
        Subst::Attr => {
            if attr.is_empty() {
                return Err(Errno::EINVAL);
            }
            // "[dmi/id]product_name", the attribute of the device, or that of the parent other matches have selected.
            let value = udev_resolve_subsys_kernel_value(attr, UDEV_NAME_SIZE)
                .or_else(|_| sysattr_bytes(dev, attr))
                .or_else(|e| match &event.dev_parent {
                    Some(parent) if parent.syspath() != dev.syspath() => {
                        sysattr_bytes(parent, attr)
                    }
                    _ => Err(e),
                });
            if let Ok(value) = value {
                let mut v = Buffer::new(UDEV_NAME_SIZE);
                v.push(&value);
                trim_trailing_whitespace(&mut v.text);
                let count = udev_replace_chars(&mut v.text, UDEV_ALLOWED_CHARS_INPUT);
                if count > 0 {
                    log_device_debug!(dev, "{count} character(s) replaced");
                }
                dest.push(&v.text);
                dest.truncated |= v.truncated;
            }
        }
        Subst::Parent => {
            let parent = match dev.parent() {
                Err(Errno::ENOENT) => return Ok(dest),
                r => r?,
            };
            dest.push(without_dev(&optional(parent.devname())?).as_bytes());
        }
        Subst::Devnode => dest.push(optional(dev.devname())?.as_bytes()),
        Subst::Name => {
            if let Some(name) = &event.name {
                dest.push(name.as_bytes());
            } else if let Ok(devname) = dev.devname() {
                dest.push(without_dev(&devname).as_bytes());
            } else {
                dest.push(dev.sysname()?.as_bytes());
            }
        }
        Subst::Links => {
            for link in dev.devlinks() {
                if !dest.text.is_empty() {
                    dest.push(b" ");
                }
                dest.push(without_dev(&link).as_bytes());
                if dest.truncated {
                    break;
                }
            }
        }
        Subst::Root => dest.push(b"/dev"),
        Subst::Sys => dest.push(b"/sys"),
        Subst::Env => {
            if attr.is_empty() {
                return Err(Errno::EINVAL);
            }
            dest.push(optional(event.property_value_with_fallback(attr))?.as_bytes());
        }
    }
    Ok(dest)
}

/// Replaces `%` and `$` sequences in `src`. The result has less than `size` bytes, and the second return value tells
/// whether something is missing because of that.
pub fn udev_event_apply_format(
    event: &UdevEvent,
    src: &str,
    size: usize,
    replace_whitespace: bool,
) -> (String, bool) {
    let mut dest = Buffer::new(size);
    let mut s = src;
    while !s.is_empty() {
        let (t, attr) = match get_subst_type(&mut s, false) {
            Err(e) => {
                log_device_full_errno_field!(
                    &event.dev,
                    LOG_WARNING,
                    e,
                    "Invalid format string, ignoring: {src}"
                );
                break;
            }
            Ok(Parsed::Literal) => {
                let c = s.chars().next().map_or(0, char::len_utf8);
                dest.push(&s.as_bytes()[..c]);
                if dest.truncated {
                    break;
                }
                s = &s[c..];
                continue;
            }
            Ok(Parsed::Substitution(t, attr)) => (t, attr),
        };

        let subst = match udev_event_subst_format(event, t, attr, size - dest.text.len()) {
            Ok(subst) => subst,
            Err(e) => {
                let (name, fmt, _) = MAP.iter().find(|m| m.2 == t).unwrap_or(&MAP[0]);
                log_device_warning_errno!(
                    &event.dev,
                    e,
                    "Failed to substitute variable '${name}' or apply format '%{fmt}', ignoring"
                );
                break;
            }
        };
        dest.truncated |= subst.truncated;
        // The output of a program has its spaces handled elsewhere.
        if replace_whitespace && t != Subst::Result {
            dest.text
                .extend(udev_replace_whitespace(&subst.text, subst.text.len()));
        } else {
            dest.text.extend(subst.text);
        }
    }
    (into_string(dest.text), dest.truncated)
}

/// The position in `value` and a hint if there is something wrong with it.
pub fn udev_check_format(value: &str) -> std::result::Result<(), (usize, &'static str)> {
    let mut s = value;
    while !s.is_empty() {
        let offset = |s: &str| value.len() - s.len();
        match get_subst_type(&mut s, true) {
            Err(_) => return Err((offset(s), "invalid substitution type")),
            Ok(Parsed::Literal) => s = &s[s.chars().next().map_or(0, char::len_utf8)..],
            Ok(Parsed::Substitution(Subst::Attr | Subst::Env, "")) => {
                return Err((offset(s), "attribute value missing"));
            }
            Ok(Parsed::Substitution(Subst::Result, attr)) if !attr.is_empty() => {
                if safe_atou_optional_plus(attr).is_err() {
                    return Err((offset(s), "attribute value not a valid number"));
                }
            }
            Ok(Parsed::Substitution(..)) => {}
        }
    }
    Ok(())
}

/// Subsystem, name and attribute of `[SUBSYSTEM/KERNEL]ATTRIBUTE`.
fn split_subsys_kernel(s: &str) -> Result<(&str, &str, Option<&str>)> {
    let (subsys, rest) = s
        .strip_prefix('[')
        .and_then(|s| s.split_once('/'))
        .ok_or(Errno::EINVAL)?;
    let (sysname, attr) = rest.split_once(']').ok_or(Errno::EINVAL)?;
    let attr = attr.strip_prefix('/').unwrap_or(attr);
    Ok((subsys, sysname, Some(attr).filter(|a| !a.is_empty())))
}

fn limited(mut v: Vec<u8>, size: usize) -> Vec<u8> {
    v.truncate(size - 1);
    v
}

/// `udev_resolve_subsys_kernel()` with `read_value`: the value of the attribute `[SUBSYSTEM/KERNEL]ATTRIBUTE`, empty
/// if it cannot be read.
pub fn udev_resolve_subsys_kernel_value(s: &str, size: usize) -> Result<Vec<u8>> {
    let (subsys, sysname, attr) = split_subsys_kernel(s)?;
    let attr = attr.ok_or(Errno::EINVAL)?;
    let dev = Device::new_from_subsystem_sysname(subsys, sysname)?;
    let value = match sysattr_bytes(&dev, attr) {
        Err(e) if errno_is_privilege(e) || e == Errno::ENOENT => Vec::new(),
        r => limited(r?, size),
    };
    log_debug!(
        "value '[{subsys}/{sysname}]{attr}' is '{}'",
        String::from_utf8_lossy(&value)
    );
    Ok(value)
}

/// `udev_resolve_subsys_kernel()` without `read_value`: the path of the attribute.
pub fn udev_resolve_subsys_kernel(s: &str, size: usize) -> Result<String> {
    let (subsys, sysname, attr) = split_subsys_kernel(s)?;
    let dev = Device::new_from_subsystem_sysname(subsys, sysname)?;
    let mut path = dev.syspath();
    if let Some(attr) = attr {
        path.push('/');
        path.push_str(attr);
    }
    let path = into_string(limited(path.into_bytes(), size));
    log_debug!(
        "path '[{subsys}/{sysname}]{}' is '{path}'",
        attr.unwrap_or_default()
    );
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::udev_def::EventMode;

    fn path(s: &str) -> Result<String> {
        udev_resolve_subsys_kernel(s, 4096)
    }

    fn value(s: &str) -> Result<String> {
        udev_resolve_subsys_kernel_value(s, 4096).map(|v| String::from_utf8(v).unwrap())
    }

    #[test]
    fn resolves_subsystem_and_kernel_name() {
        for s in ["hoge", "[hoge", "[hoge/foo", "[hoge/]"] {
            assert_eq!(path(s), Err(Errno::EINVAL), "{s}");
        }
        let lo = "/sys/devices/virtual/net/lo";
        assert_eq!(path("[net/lo]").as_deref(), Ok(lo));
        assert_eq!(path("[net/lo]/").as_deref(), Ok(lo));
        assert_eq!(path("[net/lo]hoge"), Ok(format!("{lo}/hoge")));
        assert_eq!(path("[net/lo]/hoge"), Ok(format!("{lo}/hoge")));

        assert_eq!(value("[net/lo]"), Err(Errno::EINVAL));
        assert_eq!(value("[net/lo]/"), Err(Errno::EINVAL));
        assert_eq!(value("[net/lo]hoge").as_deref(), Ok(""));
        assert_eq!(value("[net/lo]/hoge").as_deref(), Ok(""));
        assert_eq!(value("[net/lo]address").as_deref(), Ok("00:00:00:00:00:00"));
        assert_eq!(
            value("[net/lo]/address").as_deref(),
            Ok("00:00:00:00:00:00")
        );
    }

    fn event() -> UdevEvent {
        UdevEvent::new(
            &Device::new_from_syspath("/sys/class/net/lo").unwrap(),
            None,
            EventMode::TestSpawn,
        )
    }

    #[test]
    fn too_many_links_are_truncated() {
        let event = event();
        for u in 0..32 {
            event
                .dev
                .add_devlink(&format!("/dev/link-that-is-long-{u}"))
                .unwrap();
        }
        let (dest, truncated) = udev_event_apply_format(&event, "$links", 64, false);
        assert!(truncated);
        assert_eq!(dest.len(), 63);
    }

    #[test]
    fn parts_of_a_result() {
        let mut event = event();
        event.program_result = Some(" foo  bar baz\tend".to_owned());
        let format = |s| udev_event_apply_format(&event, s, 512, false);
        assert_eq!(
            format("%c{1}-%c{3}|%c{2+}|$$%%"),
            ("foo-baz|bar baz\tend|$%".to_owned(), false)
        );
        assert_eq!(format("x%c{5}y"), ("xy".to_owned(), false));
        assert_eq!(
            format("$kernel $sysfs{ifindex} %M:%m $$ 5% $x"),
            ("lo 1 0:0 $ 5% $x".to_owned(), false)
        );
    }

    #[test]
    fn checks_formats() {
        assert_eq!(udev_check_format("$attr{x} %c %c{2+} $$ é"), Ok(()));
        assert_eq!(
            udev_check_format("a$b"),
            Err((1, "invalid substitution type"))
        );
        assert_eq!(
            udev_check_format("$env"),
            Err((4, "attribute value missing"))
        );
        assert_eq!(
            udev_check_format("%c{x}"),
            Err((5, "attribute value not a valid number"))
        );
    }
}
