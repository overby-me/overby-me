//! Match rules (bus-match.c): parsing, formatting and testing messages against them.
//!
//! Upstream compiles all rules of a connection into one tree. Here a rule stands for itself, and
//! whoever dispatches messages keeps rules and handlers together.

use crate::bus_internal::*;
use crate::bus_message::{Message, MessageType};
use sd_basic::{Errno, Result};

/// The keys in the order in which rules are sorted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MatchKey {
    Sender,
    Type,
    Destination,
    Interface,
    Member,
    Path,
    PathNamespace,
    Arg(u8),
    ArgPath(u8),
    ArgNamespace(u8),
    ArgHas(u8),
}

impl MatchKey {
    pub fn from_string(k: &str) -> Option<Self> {
        Some(match k {
            "type" => Self::Type,
            "sender" => Self::Sender,
            "destination" => Self::Destination,
            "interface" => Self::Interface,
            "member" => Self::Member,
            "path" => Self::Path,
            "path_namespace" => Self::PathNamespace,
            _ => {
                let k = k.strip_prefix("arg")?;
                let l = k.bytes().take_while(u8::is_ascii_digit).count();
                let (n, kind) = k.split_at(l);
                if l == 0 || (l > 1 && n.starts_with('0')) {
                    return None;
                }
                let n = n.parse().ok().filter(|n| *n < 64)?;
                match kind {
                    "" => Self::Arg(n),
                    "path" => Self::ArgPath(n),
                    "namespace" => Self::ArgNamespace(n),
                    "has" => Self::ArgHas(n),
                    _ => return None,
                }
            }
        })
    }
}

impl std::fmt::Display for MatchKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Type => f.write_str("type"),
            Self::Sender => f.write_str("sender"),
            Self::Destination => f.write_str("destination"),
            Self::Interface => f.write_str("interface"),
            Self::Member => f.write_str("member"),
            Self::Path => f.write_str("path"),
            Self::PathNamespace => f.write_str("path_namespace"),
            Self::Arg(n) => write!(f, "arg{n}"),
            Self::ArgPath(n) => write!(f, "arg{n}path"),
            Self::ArgNamespace(n) => write!(f, "arg{n}namespace"),
            Self::ArgHas(n) => write!(f, "arg{n}has"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchScope {
    Generic,
    /// Only messages the library makes up itself. The bus does not have to know.
    Local,
    /// Only messages of the bus driver.
    Driver,
}

/// The conditions, each key at most once. Without any it matches everything.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct MatchRule {
    components: Vec<(MatchKey, String)>,
}

impl MatchRule {
    /// `bus_match_parse()`
    pub fn parse(rule: &str) -> Result<Self> {
        let mut components = Vec::new();
        let mut rest = rule;
        while !rest.is_empty() {
            // The rules of Avahi contain spaces.
            let (key, value) = rest
                .trim_start_matches(' ')
                .split_once('=')
                .ok_or(Errno::EINVAL)?;
            let key = MatchKey::from_string(key).ok_or(Errno::EINVAL)?;
            let quoted = value.starts_with('\'');
            let end = if quoted { '\'' } else { ',' };

            let mut text = String::new();
            let mut escaped = false;
            let mut chars = value[usize::from(quoted)..].chars();
            let terminated = loop {
                match chars.next() {
                    None => break false,
                    Some('\\') if !escaped => escaped = true,
                    Some(c) if c == end && !escaped => break true,
                    Some(c) => {
                        text.push(c);
                        escaped = false;
                    }
                }
            };
            if key == MatchKey::Type && MessageType::from_string(&text).is_none() {
                return Err(Errno::EINVAL);
            }
            components.push((key, text));

            rest = chars.as_str();
            if quoted {
                if !terminated {
                    return Err(Errno::EINVAL);
                }
                if !rest.is_empty() {
                    rest = rest.strip_prefix(',').ok_or(Errno::EINVAL)?;
                }
            }
        }
        Self::from_components(components)
    }

    /// EINVAL if a key comes up twice.
    pub fn from_components(mut components: Vec<(MatchKey, String)>) -> Result<Self> {
        components.sort_by_key(|(k, _)| *k);
        if components.windows(2).any(|w| w[0].0 == w[1].0) {
            return Err(Errno::EINVAL);
        }
        Ok(Self { components })
    }

    /// The rule of `sd_bus_match_signal()`.
    pub fn signal(
        sender: Option<&str>,
        path: Option<&str>,
        interface: Option<&str>,
        member: Option<&str>,
    ) -> Result<Self> {
        if sender.is_some_and(|s| !service_name_is_valid(s))
            || path.is_some_and(|p| !object_path_is_valid(p))
            || interface.is_some_and(|i| !interface_name_is_valid(i))
            || member.is_some_and(|m| !member_name_is_valid(m))
        {
            return Err(Errno::EINVAL);
        }
        Self::from_components(
            [
                (MatchKey::Type, Some("signal")),
                (MatchKey::Sender, sender),
                (MatchKey::Path, path),
                (MatchKey::Interface, interface),
                (MatchKey::Member, member),
            ]
            .into_iter()
            .filter_map(|(k, v)| Some((k, v?.to_owned())))
            .collect(),
        )
    }

    pub fn components(&self) -> &[(MatchKey, String)] {
        &self.components
    }

    pub fn is_empty(&self) -> bool {
        self.components.is_empty()
    }

    fn get(&self, key: MatchKey) -> Option<&str> {
        self.components
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.as_str())
    }

    pub fn scope(&self) -> MatchScope {
        let sender = self.get(MatchKey::Sender);
        if sender == Some("org.freedesktop.DBus.Local")
            || self.get(MatchKey::Interface) == Some("org.freedesktop.DBus.Local")
            || self.get(MatchKey::Path) == Some("/org/freedesktop/DBus/Local")
        {
            MatchScope::Local
        } else if sender == Some("org.freedesktop.DBus") {
            MatchScope::Driver
        } else {
            MatchScope::Generic
        }
    }

    /// Whether the rule applies. Leaves the read position of the message alone.
    pub fn matches(&self, m: &Message) -> bool {
        let reader = m.clone();
        self.components.iter().all(|(k, v)| match k {
            MatchKey::Type => m.type_().as_str() == Some(v),
            // The bus only tells the unique name. If the rule has another one, trust the bus that it
            // only sent what we asked for.
            MatchKey::Sender => match m.sender() {
                Some(s) => s == v || (s.starts_with(':') && !v.starts_with(':')),
                None => false,
            },
            MatchKey::Destination => m.destination() == Some(v),
            MatchKey::Interface => m.interface() == Some(v),
            MatchKey::Member => m.member() == Some(v),
            MatchKey::Path => m.path() == Some(v),
            MatchKey::PathNamespace => m.path().is_some_and(|p| path_simple_pattern(v, p)),
            MatchKey::Arg(n) => reader.get_arg((*n).into()).is_ok_and(|a| a == v),
            MatchKey::ArgPath(n) => reader
                .get_arg((*n).into())
                .is_ok_and(|a| path_complex_pattern(v, a)),
            MatchKey::ArgNamespace(n) => reader
                .get_arg((*n).into())
                .is_ok_and(|a| namespace_simple_pattern(v, a)),
            MatchKey::ArgHas(n) => reader
                .get_arg_strv((*n).into())
                .is_ok_and(|l| l.contains(&v.as_str())),
        })
    }
}

/// `bus_match_to_string()`
impl std::fmt::Display for MatchRule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (i, (k, v)) in self.components.iter().enumerate() {
            if i > 0 {
                f.write_str(",")?;
            }
            write!(f, "{k}='{v}'")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULES: &[(&str, u32)] = &[
        (
            "arg2='wal\\'do',sender='foo',type='signal',interface='bar.x',",
            1,
        ),
        (
            "arg2='wal\\'do2',sender='foo',type='signal',interface='bar.x',",
            2,
        ),
        (
            "arg3='test',sender='foo',type='signal',interface='bar.x',",
            3,
        ),
        (
            "arg3='test',sender='foo',type='method_call',interface='bar.x',",
            4,
        ),
        ("", 5),
        ("interface='quux.x'", 6),
        ("interface='bar.x'", 7),
        ("member='waldo',path='/foo/bar'", 8),
        ("path='/foo/bar'", 9),
        ("path_namespace='/foo'", 10),
        ("path_namespace='/foo/quux'", 11),
        ("arg1='two'", 12),
        ("member='waldo',arg2path='/prefix/'", 13),
        ("member=waldo,path='/foo/bar',arg3namespace='prefix'", 14),
        ("arg4has='pi'", 15),
        ("arg4has='pa'", 16),
        ("arg4has='po'", 17),
        ("arg4='pi'", 18),
    ];

    #[test]
    fn matches() {
        let mut m = Message::new_signal("/foo/bar", "bar.x", "waldo").unwrap();
        m.append_args(&(
            "one",
            "two",
            "/prefix/three",
            "prefix.four",
            ["pi", "pa", "po"],
        ))
        .unwrap();
        m.seal(1, 0).unwrap();

        let matching: Vec<u32> = RULES
            .iter()
            .filter(|(r, _)| MatchRule::parse(r).unwrap().matches(&m))
            .map(|(_, n)| *n)
            .collect();
        assert_eq!(matching, [5, 7, 8, 9, 10, 12, 13, 14, 15, 16, 17]);
        assert_eq!(m.read::<&str>(), Ok("one"));
    }

    #[test]
    fn keys() {
        for n in 0..64 {
            for k in [
                MatchKey::Arg(n),
                MatchKey::ArgPath(n),
                MatchKey::ArgNamespace(n),
                MatchKey::ArgHas(n),
            ] {
                assert_eq!(MatchKey::from_string(&k.to_string()), Some(k));
            }
        }
        for k in [
            "arg", "arg64", "arg00", "arg100", "arg1foo", "root", "leaf", "foo", "",
        ] {
            assert_eq!(MatchKey::from_string(k), None, "{k}");
        }
    }

    #[test]
    fn scope() {
        for (r, scope) in [
            ("interface='foobar'", MatchScope::Generic),
            ("", MatchScope::Generic),
            ("interface='org.freedesktop.DBus.Local'", MatchScope::Local),
            ("sender='org.freedesktop.DBus.Local'", MatchScope::Local),
            (
                "member='gurke',path='/org/freedesktop/DBus/Local'",
                MatchScope::Local,
            ),
            (
                "arg2='piep',sender='org.freedesktop.DBus',member='waldo'",
                MatchScope::Driver,
            ),
        ] {
            assert_eq!(MatchRule::parse(r).unwrap().scope(), scope, "{r}");
        }
    }

    #[test]
    fn parse_and_format() {
        let r =
            MatchRule::parse("member=waldo,path='/foo/bar', type='signal',sender='a.b'").unwrap();
        assert_eq!(
            r.to_string(),
            "sender='a.b',type='signal',member='waldo',path='/foo/bar'"
        );
        for r in [
            "foo",
            "foo='bar'",
            "type='foo'",
            "member='a',member='b'",
            "member='a",
            "member='a'x",
            "member='a', ",
        ] {
            assert_eq!(MatchRule::parse(r), Err(Errno::EINVAL), "{r}");
        }
    }
}
