//! `bus-introspect.c`

use std::ffi::c_char;
use std::io::Write;

use super::internal::object_path_startswith;
use super::objects::{bus_vtable_has_names, vtable_elements};
use super::signature::signature_element_length;
use super::types::*;
use super::util::*;

const DOCTYPE: &str = "\
<!DOCTYPE node PUBLIC \"-//freedesktop//DTD D-BUS Object Introspection 1.0//EN\"
\"https://www.freedesktop.org/standards/dbus/1.0/introspect.dtd\">
<node>
";

const DEFAULT_INTERFACES: &str = r#" <interface name="org.freedesktop.DBus.Peer">
  <method name="Ping"/>
  <method name="GetMachineId">
   <arg type="s" name="machine_uuid" direction="out"/>
  </method>
 </interface>
 <interface name="org.freedesktop.DBus.Introspectable">
  <method name="Introspect">
   <arg name="xml_data" type="s" direction="out"/>
  </method>
 </interface>
 <interface name="org.freedesktop.DBus.Properties">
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

const OBJECT_MANAGER: &str = r#" <interface name="org.freedesktop.DBus.ObjectManager">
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

/// Writing to memory does not fail.
macro_rules! put {
    ($self:ident, $($arg:tt)+) => {
        let _ = write!($self.xml, $($arg)+);
    };
}

pub(super) struct Introspect {
    xml: Vec<u8>,
    trusted: bool,
    interface_name: Option<String>,
}

impl Introspect {
    pub(super) fn new(trusted: bool, object_manager: bool) -> Self {
        let object_manager = if object_manager { OBJECT_MANAGER } else { "" };
        Self {
            xml: [DOCTYPE, DEFAULT_INTERFACES, object_manager]
                .concat()
                .into_bytes(),
            trusted,
            interface_name: None,
        }
    }

    /// Several vtables next to each other may be for the same interface.
    fn set_interface_name(&mut self, name: Option<&str>) {
        if self.interface_name.as_deref() == name {
            return;
        }
        if self.interface_name.is_some() {
            put!(self, " </interface>\n");
        }
        if let Some(name) = name {
            put!(self, " <interface name=\"{name}\">\n");
        }
        self.interface_name = name.map(str::to_owned);
    }

    pub(super) unsafe fn write_child_nodes<'a>(
        &mut self,
        nodes: impl Iterator<Item = &'a std::ffi::CStr>,
        prefix: *const c_char,
    ) {
        self.set_interface_name(None);
        for node in nodes {
            let e = object_path_startswith(node.as_ptr(), prefix);
            if !isempty(e) {
                put!(self, " <node name=\"{}\"/>\n", text(e));
            }
        }
    }

    unsafe fn write_flags(&mut self, v: *const sd_bus_vtable) {
        let (type_, flags) = (sd_bus_vtable::type_(v), sd_bus_vtable::flags(v));
        let has = |flag| flags & flag != 0;
        let writable = type_ == SD_BUS_VTABLE_WRITABLE_PROPERTY;
        let mut annotations = Vec::new();
        if has(SD_BUS_VTABLE_DEPRECATED) {
            annotations.push(("org.freedesktop.DBus.Deprecated", "true"));
        }
        if type_ == SD_BUS_VTABLE_METHOD && has(SD_BUS_VTABLE_METHOD_NO_REPLY) {
            annotations.push(("org.freedesktop.DBus.Method.NoReply", "true"));
        }
        if writable || type_ == SD_BUS_VTABLE_PROPERTY {
            if has(SD_BUS_VTABLE_PROPERTY_EXPLICIT) {
                annotations.push(("org.freedesktop.systemd1.Explicit", "true"));
            }
            let emits_changed = "org.freedesktop.DBus.Property.EmitsChangedSignal";
            if has(SD_BUS_VTABLE_PROPERTY_CONST) {
                annotations.push((emits_changed, "const"));
            } else if has(SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION) {
                annotations.push((emits_changed, "invalidates"));
            } else if !has(SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE) {
                annotations.push((emits_changed, "false"));
            }
        }
        if !self.trusted
            && (writable || type_ == SD_BUS_VTABLE_METHOD)
            && !has(SD_BUS_VTABLE_UNPRIVILEGED)
        {
            annotations.push(("org.freedesktop.systemd1.Privileged", "true"));
        }
        for (name, value) in annotations {
            put!(self, "   <annotation name=\"{name}\" value=\"{value}\"/>\n");
        }
    }

    /// Takes the names of the arguments, if there are any.
    unsafe fn write_arguments(
        &mut self,
        signature: *const c_char,
        names: &mut *const c_char,
        direction: Option<&str>,
    ) {
        let mut signature = strempty(signature);
        let mut l = 0;
        while *signature != 0 && signature_element_length(signature, &mut l) >= 0 {
            put!(self, "   <arg type=\"{}\"", &text(signature)[..l]);
            if **names != 0 {
                put!(self, " name=\"{}\"", text(*names));
                *names = names.add(libc::strlen(*names) + 1);
            }
            if let Some(direction) = direction {
                put!(self, " direction=\"{direction}\"");
            }
            put!(self, "/>\n");
            signature = signature.add(l);
        }
    }

    pub(super) unsafe fn write_interface(
        &mut self,
        name: *const c_char,
        vtable: *const sd_bus_vtable,
    ) {
        self.set_interface_name(Some(text(name)));
        if sd_bus_vtable::flags(vtable) & SD_BUS_VTABLE_DEPRECATED != 0 {
            put!(
                self,
                "  <annotation name=\"org.freedesktop.DBus.Deprecated\" value=\"true\"/>\n"
            );
        }
        let has_names = bus_vtable_has_names(vtable);
        for v in vtable_elements(vtable) {
            if sd_bus_vtable::flags(v) & SD_BUS_VTABLE_HIDDEN != 0 {
                continue;
            }
            match sd_bus_vtable::type_(v) {
                SD_BUS_VTABLE_METHOD => {
                    let method = (*v).x.method;
                    let mut names = strempty(if has_names {
                        method.names
                    } else {
                        std::ptr::null()
                    });
                    put!(self, "  <method name=\"{}\">\n", text(method.member));
                    self.write_arguments(method.signature, &mut names, Some("in"));
                    self.write_arguments(method.result, &mut names, Some("out"));
                    self.write_flags(v);
                    put!(self, "  </method>\n");
                }
                type_ @ (SD_BUS_VTABLE_PROPERTY | SD_BUS_VTABLE_WRITABLE_PROPERTY) => {
                    let property = (*v).x.property;
                    let access = if type_ == SD_BUS_VTABLE_WRITABLE_PROPERTY {
                        "readwrite"
                    } else {
                        "read"
                    };
                    put!(
                        self,
                        "  <property name=\"{}\" type=\"{}\" access=\"{access}\">\n",
                        text(property.member),
                        text(property.signature)
                    );
                    self.write_flags(v);
                    put!(self, "  </property>\n");
                }
                SD_BUS_VTABLE_SIGNAL => {
                    let signal = (*v).x.signal;
                    let mut names = strempty(if has_names {
                        signal.names
                    } else {
                        std::ptr::null()
                    });
                    put!(self, "  <signal name=\"{}\">\n", text(signal.member));
                    self.write_arguments(signal.signature, &mut names, None);
                    self.write_flags(v);
                    put!(self, "  </signal>\n");
                }
                _ => {}
            }
        }
    }

    pub(super) fn finish(mut self) -> Vec<u8> {
        self.set_interface_name(None);
        put!(self, "</node>\n");
        self.xml
    }
}
