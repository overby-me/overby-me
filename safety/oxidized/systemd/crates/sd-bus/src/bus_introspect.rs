//! Introspection data (bus-introspect.c). Tests and tools compare it with upstream's, byte by byte.

use crate::bus_internal::object_path_startswith;
use crate::bus_objects::*;
use crate::bus_signature::signature_element_length;
use std::fmt::Write;

const BUS_INTROSPECT_DOCTYPE: &str = r#"<!DOCTYPE node PUBLIC "-//freedesktop//DTD D-BUS Object Introspection 1.0//EN"
"https://www.freedesktop.org/standards/dbus/1.0/introspect.dtd">
"#;

const BUS_INTROSPECT_INTERFACE_PEER: &str = r#" <interface name="org.freedesktop.DBus.Peer">
  <method name="Ping"/>
  <method name="GetMachineId">
   <arg type="s" name="machine_uuid" direction="out"/>
  </method>
 </interface>
"#;

const BUS_INTROSPECT_INTERFACE_INTROSPECTABLE: &str = r#" <interface name="org.freedesktop.DBus.Introspectable">
  <method name="Introspect">
   <arg name="xml_data" type="s" direction="out"/>
  </method>
 </interface>
"#;

const BUS_INTROSPECT_INTERFACE_PROPERTIES: &str = r#" <interface name="org.freedesktop.DBus.Properties">
  <method name="Get">
   <arg name="interface_name" direction="in" type="s"/>
   <arg name="property_name" direction="in" type="s"/>
   <arg name="value" direction="out" type="v"/>
  </method>
  <method name="GetAll">
   <arg name="interface_name" direction="in" type="s"/>
   <arg name="props" direction="out" type="a{sv}"/>
  </method>
  <method name="Set">
   <arg name="interface_name" direction="in" type="s"/>
   <arg name="property_name" direction="in" type="s"/>
   <arg name="value" direction="in" type="v"/>
  </method>
  <signal name="PropertiesChanged">
   <arg type="s" name="interface_name"/>
   <arg type="a{sv}" name="changed_properties"/>
   <arg type="as" name="invalidated_properties"/>
  </signal>
 </interface>
"#;

const BUS_INTROSPECT_INTERFACE_OBJECT_MANAGER: &str = r#" <interface name="org.freedesktop.DBus.ObjectManager">
  <method name="GetManagedObjects">
   <arg type="a{oa{sa{sv}}}" name="object_paths_interfaces_and_properties" direction="out"/>
  </method>
  <signal name="InterfacesAdded">
   <arg type="o" name="object_path"/>
   <arg type="a{sa{sv}}" name="interfaces_and_properties"/>
  </signal>
  <signal name="InterfacesRemoved">
   <arg type="o" name="object_path"/>
   <arg type="as" name="interfaces"/>
  </signal>
 </interface>
"#;

/// Writes the description of one object.
pub struct Introspect {
    out: String,
    interface_name: Option<String>,
    trusted: bool,
}

impl Introspect {
    /// `introspect_begin()`: with `trusted` nothing is marked as privileged, as nothing is.
    pub fn new(trusted: bool) -> Self {
        Self {
            out: format!("{BUS_INTROSPECT_DOCTYPE}<node>\n"),
            interface_name: None,
            trusted,
        }
    }

    pub fn write_default_interfaces(&mut self, object_manager: bool) {
        self.out.push_str(BUS_INTROSPECT_INTERFACE_PEER);
        self.out.push_str(BUS_INTROSPECT_INTERFACE_INTROSPECTABLE);
        self.out.push_str(BUS_INTROSPECT_INTERFACE_PROPERTIES);
        if object_manager {
            self.out.push_str(BUS_INTROSPECT_INTERFACE_OBJECT_MANAGER);
        }
    }

    /// Several tables of one interface become one.
    fn set_interface_name(&mut self, name: Option<&str>) {
        if self.interface_name.as_deref() == name {
            return;
        }
        if self.interface_name.is_some() {
            self.out.push_str(" </interface>\n");
        }
        if let Some(name) = name {
            let _ = writeln!(self.out, " <interface name=\"{name}\">");
        }
        self.interface_name = name.map(Into::into);
    }

    pub fn write_child_nodes<'a>(
        &mut self,
        nodes: impl IntoIterator<Item = &'a str>,
        prefix: &str,
    ) {
        self.set_interface_name(None);
        for node in nodes {
            if let Some(e) = object_path_startswith(node, prefix).filter(|e| !e.is_empty()) {
                let _ = writeln!(self.out, " <node name=\"{e}\"/>");
            }
        }
    }

    fn annotation(&mut self, name: &str, value: &str) {
        let _ = writeln!(
            self.out,
            "   <annotation name=\"{name}\" value=\"{value}\"/>"
        );
    }

    fn write_deprecated(&mut self, flags: u64) {
        if flags & SD_BUS_VTABLE_DEPRECATED != 0 {
            self.annotation("org.freedesktop.DBus.Deprecated", "true");
        }
    }

    fn write_privileged(&mut self, flags: u64) {
        if !self.trusted && flags & SD_BUS_VTABLE_UNPRIVILEGED == 0 {
            self.annotation("org.freedesktop.systemd1.Privileged", "true");
        }
    }

    fn write_arguments(&mut self, args: &[Arg], direction: &str) {
        for (signature, name) in args {
            // One name may cover only one type, but without names several can come at once.
            let mut s = *signature;
            while let Ok(l) = signature_element_length(s) {
                let _ = write!(self.out, "   <arg type=\"{}\"", &s[..l]);
                if !name.is_empty() {
                    let _ = write!(self.out, " name=\"{name}\"");
                }
                if !direction.is_empty() {
                    let _ = write!(self.out, " direction=\"{direction}\"");
                }
                self.out.push_str("/>\n");
                s = &s[l..];
            }
        }
    }

    pub fn write_interface<M, O>(&mut self, name: &str, vtable: &Vtable<M, O>) {
        self.set_interface_name(Some(name));

        if vtable.flags & SD_BUS_VTABLE_DEPRECATED != 0 {
            self.out.push_str(
                "  <annotation name=\"org.freedesktop.DBus.Deprecated\" value=\"true\"/>\n",
            );
        }

        for e in vtable.entries {
            let flags = e.flags();
            if flags & SD_BUS_VTABLE_HIDDEN != 0 {
                continue;
            }
            match e {
                VtableEntry::Method(m) => {
                    let _ = writeln!(self.out, "  <method name=\"{}\">", m.member);
                    self.write_arguments(m.args, "in");
                    self.write_arguments(m.result, "out");
                    self.write_deprecated(flags);
                    if flags & SD_BUS_VTABLE_METHOD_NO_REPLY != 0 {
                        self.annotation("org.freedesktop.DBus.Method.NoReply", "true");
                    }
                    self.write_privileged(flags);
                    self.out.push_str("  </method>\n");
                }
                VtableEntry::Property(p) => {
                    let _ = writeln!(
                        self.out,
                        "  <property name=\"{}\" type=\"{}\" access=\"{}\">",
                        p.member,
                        p.signature,
                        if p.set.is_some() { "readwrite" } else { "read" }
                    );
                    self.write_deprecated(flags);
                    if flags & SD_BUS_VTABLE_PROPERTY_EXPLICIT != 0 {
                        self.annotation("org.freedesktop.systemd1.Explicit", "true");
                    }
                    const EMITS: &str = "org.freedesktop.DBus.Property.EmitsChangedSignal";
                    if flags & SD_BUS_VTABLE_PROPERTY_CONST != 0 {
                        self.annotation(EMITS, "const");
                    } else if flags & SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION != 0 {
                        self.annotation(EMITS, "invalidates");
                    } else if flags & SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE == 0 {
                        self.annotation(EMITS, "false");
                    }
                    if p.set.is_some() {
                        self.write_privileged(flags);
                    }
                    self.out.push_str("  </property>\n");
                }
                VtableEntry::Signal(s) => {
                    let _ = writeln!(self.out, "  <signal name=\"{}\">", s.member);
                    self.write_arguments(s.args, "");
                    self.write_deprecated(flags);
                    self.out.push_str("  </signal>\n");
                }
            }
        }
    }

    pub fn finish(mut self) -> String {
        self.set_interface_name(None);
        self.out.push_str("</node>\n");
        self.out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus_message::Message;
    use crate::error::BusResult;

    fn nop(_: &mut (), _: &(), _: &Message) -> BusResult {
        Ok(())
    }

    fn get(_: &mut (), _: &(), _: &mut Message) -> BusResult {
        Ok(())
    }

    /// test-vtable-data.h
    static VTABLE1: Vtable<(), ()> = Vtable::new(
        0,
        &[
            Vtable::method("Hello", &[("ssas", "")], &[("a(uu)", "")], nop, 0),
            Vtable::method("DeprecatedHello", &[], &[], nop, SD_BUS_VTABLE_DEPRECATED),
            Vtable::method(
                "DeprecatedHelloNoReply",
                &[],
                &[],
                nop,
                SD_BUS_VTABLE_DEPRECATED | SD_BUS_VTABLE_METHOD_NO_REPLY,
            ),
            Vtable::signal("Wowza", &[("sss", "")], 0),
            Vtable::signal("DeprecatedWowza", &[("ut", "")], SD_BUS_VTABLE_DEPRECATED),
            Vtable::writable_property("AProperty", "s", get, nop, 0),
            Vtable::property(
                "AReadOnlyDeprecatedProperty",
                "(ut)",
                get,
                SD_BUS_VTABLE_DEPRECATED,
            ),
            Vtable::property(
                "ChangingProperty",
                "t",
                get,
                SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE,
            ),
            Vtable::property(
                "Invalidating",
                "t",
                get,
                SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION,
            ),
            Vtable::property(
                "Constant",
                "t",
                get,
                SD_BUS_VTABLE_PROPERTY_CONST | SD_BUS_VTABLE_PROPERTY_EXPLICIT,
            ),
        ],
    );

    static VTABLE2: Vtable<(), ()> = Vtable::new(
        0,
        &[
            Vtable::method(
                "AlterSomething",
                &[("s", "")],
                &[("s", "")],
                nop,
                SD_BUS_VTABLE_UNPRIVILEGED,
            ),
            Vtable::method("Exit", &[], &[], nop, 0),
            Vtable::method("AlterSomething2", &[("s", "")], &[("s", "")], nop, 0),
            Vtable::method("Exit2", &[], &[], nop, 0),
            Vtable::method(
                "AlterSomething3",
                &[("s", "string"), ("o", "path")],
                &[("s", "returnstring")],
                nop,
                0,
            ),
            Vtable::method(
                "Exit3",
                &[("b", "with_confirmation"), ("x", "after_msec")],
                &[("b", "accepted"), ("b", "scheduled")],
                nop,
                0,
            ),
            Vtable::property("Value", "s", get, SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE),
            Vtable::property(
                "Value2",
                "s",
                get,
                SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION,
            ),
            Vtable::property("Value3", "s", get, SD_BUS_VTABLE_PROPERTY_CONST),
            Vtable::property("Value4", "s", get, 0),
            Vtable::property(
                "AnExplicitProperty",
                "s",
                get,
                SD_BUS_VTABLE_PROPERTY_EXPLICIT | SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION,
            ),
            Vtable::writable_property("Something", "s", get, nop, 0),
            Vtable::writable_property("AutomaticStringProperty", "s", get, nop, 0),
            Vtable::writable_property("AutomaticIntegerProperty", "u", get, nop, 0),
            Vtable::nop_method("NoOperation", 0),
            Vtable::signal("DummySignal", &[("b", "")], 0),
            Vtable::signal("DummySignal2", &[("so", "")], 0),
            Vtable::signal("DummySignal3", &[("s", "string"), ("o", "path")], 0),
        ],
    );

    static VTABLE_DEPRECATED: Vtable<(), ()> = Vtable::new(SD_BUS_VTABLE_DEPRECATED, &[]);

    static VTABLE_221: Vtable<(), ()> = Vtable::new(0, &[Vtable::method("Exit", &[], &[], nop, 0)]);

    #[test]
    fn same_as_c() {
        // What test-bus-introspect prints with the C library.
        let expected = include_str!("../testdata/introspect.xml");
        let vtables = [&VTABLE1, &VTABLE2, &VTABLE_DEPRECATED, &VTABLE_221];

        let ours: Vec<String> = vtables
            .iter()
            .map(|v| {
                let mut i = Introspect::new(false);
                i.write_interface("org.foo", v);
                i.write_interface("org.foo.bar", v);
                i.finish()
            })
            .collect();
        for (ours, expected) in ours.iter().zip(expected.split_inclusive(
            "</node>
",
        )) {
            assert_eq!(ours, expected.trim_start());
        }
        assert_eq!(expected.matches("</node>").count(), vtables.len());
    }
}
