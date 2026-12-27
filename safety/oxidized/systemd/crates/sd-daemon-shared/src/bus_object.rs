//! `src/shared/bus-object.c`: tables of what a daemon offers on the bus, for registering it and for `--bus-introspect=`.

use indexmap::IndexSet;
use sd_basic::{Errno, Result, log_debug, log_error, log_error_errno};
use sd_bus::bus_internal::interface_name_is_valid;
use sd_bus::bus_introspect::Introspect;
use sd_bus::bus_objects::{NodeEnumerator, ObjectFind};
use sd_bus::{ObjectServer, Vtable};

/// A table for all objects below a path that the function knows.
pub type FallbackVtable<M, O> = (&'static Vtable<M, O>, ObjectFind<M, O>);

pub struct BusObjectImplementation<M: 'static, O: 'static> {
    pub path: &'static str,
    pub interface: &'static str,
    pub vtables: &'static [&'static Vtable<M, O>],
    pub fallback_vtables: &'static [FallbackVtable<M, O>],
    pub node_enumerator: Option<NodeEnumerator<M>>,
    pub manager: bool,
    pub children: &'static [BusObjectImplementation<M, O>],
}

impl<M: 'static, O: Clone + 'static> BusObjectImplementation<M, O> {
    pub const fn new(path: &'static str, interface: &'static str) -> Self {
        Self {
            path,
            interface,
            vtables: &[],
            fallback_vtables: &[],
            node_enumerator: None,
            manager: false,
            children: &[],
        }
    }
}

/// `object` is what the handlers of tables that are not fallbacks get.
pub fn bus_add_implementation<M: 'static, O: Clone + 'static>(
    server: &ObjectServer<M, O>,
    i: &BusObjectImplementation<M, O>,
    object: &O,
) -> Result {
    log_debug!(
        "Registering bus object implementation for path={} iface={}",
        i.path,
        i.interface
    );
    let failed = |e: Errno| {
        log_error_errno!(
            e,
            "Failed to register bus path {} with interface {}",
            i.path,
            i.interface
        )
    };
    for vtable in i.vtables {
        server
            .add_object_vtable(i.path, i.interface, vtable, object.clone())
            .map_err(failed)?;
    }
    for (vtable, find) in i.fallback_vtables {
        server
            .add_fallback_vtable(i.path, i.interface, vtable, *find)
            .map_err(failed)?;
    }
    if let Some(enumerator) = i.node_enumerator {
        server
            .add_node_enumerator(i.path, enumerator)
            .map_err(|e| log_error_errno!(e, "Failed to add node enumerator for {}", i.path))?;
    }
    if i.manager {
        server
            .add_object_manager(i.path)
            .map_err(|e| log_error_errno!(e, "Failed to add object manager for {}", i.path))?;
    }
    i.children
        .iter()
        .try_for_each(|c| bus_add_implementation(server, c, object))
}

fn find_implementation<M, O: Clone>(
    pattern: &str,
    objects: &'static [BusObjectImplementation<M, O>],
) -> Option<&'static BusObjectImplementation<M, O>> {
    objects.iter().find_map(|i| {
        if pattern == i.path || pattern == i.interface {
            Some(i)
        } else {
            find_implementation(pattern, i.children)
        }
    })
}

fn bus_introspect_implementation<M, O>(intro: &mut Introspect, i: &BusObjectImplementation<M, O>) {
    for vtable in i
        .vtables
        .iter()
        .chain(i.fallback_vtables.iter().map(|(v, _)| v))
    {
        intro.write_interface(i.interface, vtable);
    }
}

fn list_paths<M, O>(out: &mut String, objects: &[BusObjectImplementation<M, O>]) {
    for i in objects {
        *out += &format!("{}\t{}\n", i.path, i.interface);
        list_paths(out, i.children);
    }
}

/// `pattern` is a path, an interface, or "list". Returns the text to print.
pub fn bus_introspect_implementations<M, O: Clone>(
    pattern: &str,
    objects: &'static [BusObjectImplementation<M, O>],
) -> Result<String> {
    if pattern == "list" {
        let mut out = String::new();
        list_paths(&mut out, objects);
        return Ok(out);
    }

    let is_interface = interface_name_is_valid(pattern);
    let i = find_implementation(pattern, objects).ok_or_else(|| {
        log_error!(
            "{} {pattern} not found",
            if is_interface {
                "Interface"
            } else {
                "Object path"
            }
        );
        Errno::ENOENT
    })?;

    // Not trusted, for all annotations about privileges to be there.
    let mut intro = Introspect::new(false);
    intro.write_default_interfaces(i.manager);

    // A fallback table can add to what objects at the same path have from another interface.
    let main = (!i.fallback_vtables.is_empty() && is_interface)
        .then(|| find_implementation(i.path, objects))
        .flatten();
    if let Some(main) = main {
        bus_introspect_implementation(&mut intro, main);
    }
    if !main.is_some_and(|main| std::ptr::eq(main, i)) {
        bus_introspect_implementation(&mut intro, i);
    }

    let nodes: IndexSet<&str> = i.children.iter().map(|c| c.path).collect();
    intro.write_child_nodes(nodes, i.path);
    Ok(intro.finish())
}
