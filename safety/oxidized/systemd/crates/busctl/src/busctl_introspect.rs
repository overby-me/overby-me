//! Reads introspection data (busctl-introspect.c).

use crate::xml::{Token, Tokenizer, is_whitespace};
use sd_basic::{Errno, Result, log_error, log_error_errno_field};
use sd_bus::bus_objects::*;
use sd_shared::log_error_synthetic;

const NODE_DEPTH_MAX: u32 = 16;

/// What is found, in the order of the closing tags. Only the outermost node is the object that was
/// asked for, of the others just the paths are of interest.
pub trait IntrospectOps {
    fn on_path(&mut self, _path: &str) -> Result {
        Ok(())
    }
    fn on_interface(&mut self, _name: &str, _flags: u64) -> Result {
        Ok(())
    }
    fn on_method(&mut self, _interface: &str, _m: &Member) -> Result {
        Ok(())
    }
    fn on_signal(&mut self, _interface: &str, _m: &Member) -> Result {
        Ok(())
    }
    fn on_property(&mut self, _interface: &str, _m: &Member) -> Result {
        Ok(())
    }
}

#[derive(Default)]
pub struct Member {
    pub name: String,
    pub signature: Option<String>,
    pub result: Option<String>,
    pub writable: bool,
    pub flags: u64,
}

struct Context<'a, O> {
    ops: &'a mut O,
    xml: Tokenizer<'a>,
}

fn unexpected(what: &str) -> Errno {
    log_error_synthetic!(Errno::EINVAL, "Unexpected token in {what}.")
}

/// One part of a tag.
enum Part<'a> {
    Attribute(&'a str, &'a str),
    /// A tag inside of this one.
    Tag(&'a str),
    End,
}

impl<'a, O: IntrospectOps> Context<'a, O> {
    fn next(&mut self) -> Result<Token<'a>> {
        match self.xml.next() {
            Ok(Token::End) => Err(log_error_synthetic!(
                Errno::EBADMSG,
                "Premature end of XML data."
            )),
            Err(e) => {
                log_error!("XML parse error.");
                Err(e)
            }
            r => r,
        }
    }

    /// What comes next in the tag `name`.
    fn part(&mut self, name: &str, what: &str) -> Result<Part<'a>> {
        loop {
            match self.next()? {
                Token::AttributeName(attribute) => {
                    return match self.next()? {
                        Token::AttributeValue(value) => Ok(Part::Attribute(attribute, value)),
                        _ => Err(unexpected(what)),
                    };
                }
                Token::TagOpen(tag) => return Ok(Part::Tag(tag)),
                Token::TagCloseEmpty => return Ok(Part::End),
                Token::TagClose(tag) if tag == name => return Ok(Part::End),
                t if is_whitespace(t) => (),
                _ => return Err(unexpected(what)),
            }
        }
    }

    fn annotation(&mut self, flags: &mut u64) -> Result {
        const EMITS: u64 = SD_BUS_VTABLE_PROPERTY_CONST
            | SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE
            | SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION;

        let (mut field, mut value) = (None, None);
        loop {
            match self.part("annotation", "<annotation>")? {
                Part::Attribute("name", v) => field = Some(v),
                Part::Attribute("value", v) => value = Some(v),
                Part::Attribute(name, _) => {
                    return Err(log_error_synthetic!(
                        Errno::EBADMSG,
                        "Unexpected <annotation> attribute {name}."
                    ));
                }
                Part::Tag(_) => return Err(unexpected("<annotation>")),
                Part::End => break,
            }
        }

        match (field, value) {
            (Some("org.freedesktop.DBus.Deprecated"), Some("true")) => {
                *flags |= SD_BUS_VTABLE_DEPRECATED;
            }
            (Some("org.freedesktop.DBus.Method.NoReply"), Some("true")) => {
                *flags |= SD_BUS_VTABLE_METHOD_NO_REPLY;
            }
            (Some("org.freedesktop.DBus.Property.EmitsChangedSignal"), Some(v)) => {
                let emits = match v {
                    "const" => SD_BUS_VTABLE_PROPERTY_CONST,
                    "invalidates" => SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION,
                    "false" => 0,
                    _ => return Ok(()),
                };
                *flags = *flags & !EMITS | emits;
            }
            _ => (),
        }
        Ok(())
    }

    /// Type and direction of an argument.
    fn arg(&mut self, of: &str) -> Result<(Option<&'a str>, Option<&'a str>)> {
        let what = format!("{of} <arg>");
        let (mut type_, mut direction) = (None, None);
        loop {
            match self.part("arg", &what)? {
                Part::Attribute("name", _) => (),
                Part::Attribute("type", v) => type_ = Some(v),
                Part::Attribute("direction", v) => direction = Some(v),
                Part::Attribute(name, _) => {
                    return Err(log_error_synthetic!(
                        Errno::EBADMSG,
                        "Unexpected {what} attribute {name}."
                    ));
                }
                Part::Tag("annotation") => self.annotation(&mut 0)?,
                Part::Tag(name) => {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Unexpected {what} tag {name}."
                    ));
                }
                Part::End => return Ok((type_, direction)),
            }
        }
    }

    fn member(&mut self, kind: &'static str) -> Result<Member> {
        let what = format!("<{kind}>");
        let append = |s: &mut Option<String>, t: &str| s.get_or_insert_default().push_str(t);

        let mut m = Member::default();
        if kind == "property" {
            m.flags |= SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE;
        }
        loop {
            match self.part(kind, &what)? {
                Part::Attribute("name", v) => m.name = v.into(),
                Part::Attribute("type", v) if kind == "property" => m.signature = Some(v.into()),
                Part::Attribute("access", v) if kind == "property" => {
                    m.writable |= matches!(v, "readwrite" | "write");
                }
                Part::Attribute(name, _) => {
                    return Err(log_error_synthetic!(
                        Errno::EBADMSG,
                        "Unexpected {what} attribute {name}."
                    ));
                }
                Part::Tag("annotation") => self.annotation(&mut m.flags)?,
                Part::Tag("arg") if kind == "method" => match self.arg(kind)? {
                    (Some(t), None | Some("in")) => append(&mut m.signature, t),
                    (Some(t), Some("out")) => append(&mut m.result, t),
                    (Some(_), Some(d)) => {
                        log_error!("Unexpected method <arg> direction value '{d}'.");
                    }
                    (None, _) => (),
                },
                Part::Tag("arg") if kind == "signal" => match self.arg(kind)? {
                    (Some(t), None | Some("out")) => append(&mut m.signature, t),
                    (Some(_), Some(d)) => {
                        log_error!("Unexpected signal <arg> direction value '{d}'.");
                    }
                    (None, _) => (),
                },
                Part::Tag(name) => {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Unexpected {what} tag {name}."
                    ));
                }
                Part::End => return Ok(m),
            }
        }
    }

    fn interface(&mut self, report: bool) -> Result {
        let mut interface = "";
        let mut flags = 0;
        loop {
            match self.part("interface", "<interface>")? {
                Part::Attribute("name", v) => interface = v,
                Part::Attribute(name, _) => {
                    return Err(log_error_synthetic!(
                        Errno::EBADMSG,
                        "Unexpected <interface> attribute {name}."
                    ));
                }
                Part::Tag("method") => {
                    let m = self.member("method")?;
                    if report {
                        self.ops.on_method(interface, &m)?;
                    }
                }
                Part::Tag("signal") => {
                    let m = self.member("signal")?;
                    if report {
                        self.ops.on_signal(interface, &m)?;
                    }
                }
                Part::Tag("property") => {
                    let m = self.member("property")?;
                    if report {
                        self.ops.on_property(interface, &m)?;
                    }
                }
                Part::Tag("annotation") => self.annotation(&mut flags)?,
                Part::Tag(name) => {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Unexpected <interface> tag {name}."
                    ));
                }
                Part::End => {
                    if report {
                        self.ops.on_interface(interface, flags)?;
                    }
                    return Ok(());
                }
            }
        }
    }

    fn node(&mut self, prefix: &str, n_depth: u32) -> Result {
        if n_depth > NODE_DEPTH_MAX {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "<node> depth too high."
            ));
        }

        let mut path = prefix.to_owned();
        loop {
            match self.part("node", "<node>")? {
                Part::Attribute("name", v) if v.starts_with('/') => path = v.into(),
                Part::Attribute("name", v) => {
                    path = format!("{}/{v}", prefix.trim_end_matches('/'));
                }
                Part::Attribute(name, _) => {
                    return Err(log_error_synthetic!(
                        Errno::EBADMSG,
                        "Unexpected <node> attribute {name}."
                    ));
                }
                Part::Tag("interface") => self.interface(n_depth == 0)?,
                Part::Tag("node") => self.node(&path, n_depth + 1)?,
                Part::Tag(name) => {
                    return Err(log_error_synthetic!(
                        Errno::EBADMSG,
                        "Unexpected <node> tag {name}."
                    ));
                }
                Part::End => return self.ops.on_path(&path),
            }
        }
    }
}

/// `prefix` is the path of the object that was introspected. What is wrong with the data is logged.
pub fn parse_xml_introspect(prefix: &str, xml: &str, ops: &mut impl IntrospectOps) -> Result {
    let mut c = Context {
        ops,
        xml: Tokenizer::new(xml),
    };
    loop {
        let t = c
            .xml
            .next()
            .map_err(|e| log_error_errno_field!(e, "XML parse error"))?;
        match t {
            Token::End => return Ok(()),
            Token::TagOpen("node") => c.node(prefix, 0)?,
            Token::TagOpen(name) => {
                return Err(log_error_synthetic!(
                    Errno::EBADMSG,
                    "Unexpected tag '{name}' in introspection data."
                ));
            }
            t if is_whitespace(t) => (),
            _ => return Err(log_error_synthetic!(Errno::EBADMSG, "Unexpected token.")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sd_bus::bus_introspect::Introspect;

    #[derive(Default)]
    struct Seen(Vec<String>);

    impl IntrospectOps for Seen {
        fn on_path(&mut self, path: &str) -> Result {
            self.0.push(path.into());
            Ok(())
        }
        fn on_interface(&mut self, name: &str, flags: u64) -> Result {
            self.0.push(format!("{name} {flags}"));
            Ok(())
        }
        fn on_method(&mut self, i: &str, m: &Member) -> Result {
            self.0.push(format!(
                "{i}.{}({}) -> {} {}",
                m.name,
                m.signature.as_deref().unwrap_or("-"),
                m.result.as_deref().unwrap_or("-"),
                m.flags
            ));
            Ok(())
        }
        fn on_signal(&mut self, i: &str, m: &Member) -> Result {
            self.0.push(format!(
                "signal {i}.{}({})",
                m.name,
                m.signature.as_deref().unwrap_or("-")
            ));
            Ok(())
        }
        fn on_property(&mut self, i: &str, m: &Member) -> Result {
            self.0.push(format!(
                "property {i}.{} {} {} {}",
                m.name,
                m.signature.as_deref().unwrap_or("-"),
                m.writable,
                m.flags
            ));
            Ok(())
        }
    }

    fn parse(prefix: &str, xml: &str) -> Result<Vec<String>> {
        let mut seen = Seen::default();
        parse_xml_introspect(prefix, xml, &mut seen)?;
        Ok(seen.0)
    }

    // The documents of test-busctl-introspect.c are the default interfaces with different children.
    #[test]
    fn children() {
        for (path, child, expected) in [
            ("/", "org", "/org"),
            ("/org", "freedesktop", "/org/freedesktop"),
            (
                "/org/freedesktop",
                "LogControl1",
                "/org/freedesktop/LogControl1",
            ),
        ] {
            let mut i = Introspect::new(true);
            i.write_default_interfaces(true);
            i.write_child_nodes([expected], path);
            let xml = i.finish();
            assert!(xml.contains(&format!("<node name=\"{child}\"/>")));

            let l = parse(path, &xml).unwrap();
            let paths: Vec<&str> = l
                .iter()
                .filter(|s| s.starts_with('/'))
                .map(String::as_str)
                .collect();
            assert_eq!(paths, [expected, path]);
            for s in [
                "org.freedesktop.DBus.Peer.Ping(-) -> - 0",
                "org.freedesktop.DBus.Peer.GetMachineId(-) -> s 0",
                "org.freedesktop.DBus.Properties.Get(ss) -> v 0",
                "signal org.freedesktop.DBus.Properties.PropertiesChanged(sa{sv}as)",
                "org.freedesktop.DBus.ObjectManager 0",
            ] {
                assert!(l.iter().any(|x| x == s), "{s}");
            }
        }
    }

    #[test]
    fn details() {
        let l = parse(
            "/foo",
            r#"<node name="/bar"><!-- hi -->
             <interface name="a.b">
              <property name="P" type="s" access="readwrite"/>
              <property name="Q" type="t" access="read">
               <annotation name="org.freedesktop.DBus.Property.EmitsChangedSignal" value="const"/>
               <annotation name="org.freedesktop.DBus.Deprecated" value="true"/>
               <annotation name="something.else" value="true"/>
              </property>
              <method name="M"><annotation name="org.freedesktop.DBus.Method.NoReply" value="true"/></method>
              <annotation name="org.freedesktop.DBus.Deprecated" value="true"/>
             </interface>
             <node name="x"><interface name="c.d"><method name="Inner"/></interface><node name="y"/></node>
            </node>"#,
        )
        .unwrap();
        assert_eq!(
            l,
            [
                "property a.b.P s true 32",
                "property a.b.Q t false 17",
                "a.b.M(-) -> - 8",
                "a.b 1",
                "/bar/x/y",
                "/bar/x",
                "/bar",
            ]
        );
    }

    #[test]
    fn invalid() {
        for (xml, e) in [
            ("<foo/>", Errno::EBADMSG),
            ("foo", Errno::EBADMSG),
            ("<node", Errno::EINVAL),
            ("<node>", Errno::EBADMSG),
            ("<node foo='bar'/>", Errno::EBADMSG),
            ("<node><foo/></node>", Errno::EBADMSG),
            ("<node>x</node>", Errno::EINVAL),
            ("<node name/>", Errno::EINVAL),
            ("<node><interface><foo/></interface></node>", Errno::EINVAL),
        ] {
            assert_eq!(parse("/", xml), Err(e), "{xml}");
        }
        assert_eq!(parse("/", &"<node>".repeat(20)), Err(Errno::EINVAL));
    }
}
