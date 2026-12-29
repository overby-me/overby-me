//! `io.systemd.Resolve.Hook`: resolved asks us for the addresses of machines.

use sd_basic::constants::VARLINK_PATH_MACHINED_RESOLVE_HOOK;
use sd_basic::{Errno, Result, log_error_errno};
use sd_daemon_shared::AttachedServer;
use sd_machine_shared::local_addresses::LocalAddress;
use sd_shared::dns_domain::{DnsLabelFlags, dns_label_unescape, dns_name_is_valid};
use sd_varlink::interfaces::varlink_io_systemd_resolve_hook::VL_INTERFACE_IO_SYSTEMD_RESOLVE_HOOK;
use sd_varlink::json::{
    self, Builder, DispatchField, DispatchFlags, MANDATORY, Value, VariantType,
};
use sd_varlink::varlink_util::{varlink_many_notify, varlink_server_new};
use sd_varlink::{MethodFlags, SERVER_MODE_MKDIR_0755, ServerFlags, dispatch_table};

use crate::machine::{MachineClass, MachineId};
use crate::machined::{Link, Manager};
use crate::machined_core::machine_get_addresses;

const DNS_CLASS_IN: u16 = 1;
const DNS_TYPE_A: u16 = 1;
const DNS_TYPE_AAAA: u16 = 28;
const DNS_RCODE_SUCCESS: i64 = 0;
const DNS_RCODE_NXDOMAIN: i64 = 3;
const DNS_QUESTION_ITEMS_MAX: usize = 128;

fn make_machine_array(m: &Manager) -> Value {
    m.machines()
        .filter(|(_, machine)| machine.class != Some(MachineClass::Host) && machine.started)
        .map(|(_, machine)| Value::from(machine.name.as_str()))
        .collect::<Vec<_>>()
        .into()
}

/// To be called whenever a machine starts or ends.
pub fn manager_notify_hook_filters(m: &mut Manager) {
    if m.query_filter_subscriptions.is_empty() {
        return;
    }
    let filter = Builder::new().pair("filterDomains", make_machine_array(m));
    if let Err(e) = varlink_many_notify(&m.query_filter_subscriptions, filter) {
        log_error_errno!(e, "Failed to notify filter subscribers");
    }
}

fn vl_method_query_filter(m: &mut Manager, link: &Link, _: &Value, flags: MethodFlags) -> Result {
    let filter = Builder::new().pair("filterDomains", make_machine_array(m));
    if flags.contains(MethodFlags::MORE) {
        link.notify(filter)
            .map_err(|e| log_error_errno!(e, "Failed to notify filter subscribers"))?;
        m.query_filter_subscriptions.push(link.clone());
        Ok(())
    } else {
        link.reply(filter)
            .map_err(|e| log_error_errno!(e, "Failed to notify filter subscribers"))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct DnsResourceKey {
    class: u16,
    type_: u16,
    name: Option<String>,
}

impl DnsResourceKey {
    fn name(&self) -> &str {
        self.name.as_deref().unwrap_or("")
    }

    fn address_family(&self) -> Option<i32> {
        match (self.class, self.type_) {
            (DNS_CLASS_IN, DNS_TYPE_A) => Some(libc::AF_INET),
            (DNS_CLASS_IN, DNS_TYPE_AAAA) => Some(libc::AF_INET6),
            _ => None,
        }
    }

    fn to_json(&self) -> Value {
        Builder::new()
            .integer("class", self.class)
            .integer("type", self.type_)
            .string("name", self.name())
            .build()
    }
}

fn dispatch_resource_key(_: &str, v: &Value, _: DispatchFlags, key: &mut DnsResourceKey) -> Result {
    const TABLE: &[DispatchField<DnsResourceKey>] = dispatch_table! { DnsResourceKey;
        "class", _, json::dispatch_uint16, class, 0;
        "type", _, json::dispatch_uint16, type_, MANDATORY;
        "name", VariantType::String, json::dispatch_string, name, MANDATORY;
    };
    let mut k = DnsResourceKey {
        class: DNS_CLASS_IN,
        ..Default::default()
    };
    json::dispatch(v, TABLE, DispatchFlags::empty(), &mut k)?;
    if !dns_name_is_valid(k.name()) {
        return Err(Errno::EBADMSG);
    }
    *key = k;
    Ok(())
}

/// `dns_json_dispatch_question()`
fn dispatch_question(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    q: &mut Vec<DnsResourceKey>,
) -> Result {
    #[derive(Default)]
    struct Item {
        key: DnsResourceKey,
    }
    const TABLE: &[DispatchField<Item>] = dispatch_table! { Item;
        "key", VariantType::Object, dispatch_resource_key, key, MANDATORY;
    };
    let Some(elements) = v.as_array() else {
        json::json_log!(v, flags, "JSON field '{name}' is not an array.");
        return Err(Errno::EINVAL);
    };
    if elements.len() > DNS_QUESTION_ITEMS_MAX {
        json::json_log!(v, flags, "Too many questions in a single query.");
        return Err(Errno::E2BIG);
    }
    let mut keys = Vec::new();
    for e in elements {
        let mut item = Item::default();
        json::dispatch(e, TABLE, flags, &mut item)?;
        let known = |k: &DnsResourceKey| {
            (k.class, k.type_) == (item.key.class, item.key.type_)
                && k.name()
                    .trim_end_matches('.')
                    .eq_ignore_ascii_case(item.key.name().trim_end_matches('.'))
        };
        if !keys.iter().any(known) {
            keys.push(item.key);
        }
    }
    *q = keys;
    Ok(())
}

/// The record as in a DNS message, without compression.
fn wire_format(name: &str, type_: u16, address: &LocalAddress) -> Result<Vec<u8>> {
    let mut wire = Vec::new();
    let mut rest = name;
    loop {
        let label = dns_label_unescape(&mut rest, DnsLabelFlags::empty())?;
        wire.push(label.len() as u8);
        if label.is_empty() {
            break;
        }
        wire.extend(label);
    }
    wire.extend(type_.to_be_bytes());
    wire.extend(DNS_CLASS_IN.to_be_bytes());
    // The lifetime.
    wire.extend(0u32.to_be_bytes());
    let data = address.bytes();
    wire.extend((data.len() as u16).to_be_bytes());
    wire.extend(data);
    Ok(wire)
}

/// An entry of what `dns_answer_to_json()` makes.
fn address_record(name: &str, address: &LocalAddress) -> Result<Value> {
    let type_ = if address.address.is_ipv4() {
        DNS_TYPE_A
    } else {
        DNS_TYPE_AAAA
    };
    let key = DnsResourceKey {
        class: DNS_CLASS_IN,
        type_,
        name: Some(name.to_owned()),
    };
    let rr = Builder::new()
        .pair("key", key.to_json())
        .byte_array("address", &address.bytes());
    Ok(Builder::new()
        .pair("rr", rr)
        .base64("raw", &wire_format(name, type_, address)?)
        .build())
}

fn vl_method_resolve_record(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    #[derive(Default)]
    struct Parameters {
        question: Vec<DnsResourceKey>,
    }
    const TABLE: &[DispatchField<Parameters>] = dispatch_table! { Parameters;
        "question", VariantType::Array, dispatch_question, question, MANDATORY;
    };
    let mut p = Parameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;
    if p.question.is_empty() {
        return link.error_invalid_parameter_name("question");
    }

    let mut answer = Vec::new();
    let mut addresses: Option<(MachineId, Vec<LocalAddress>)> = None;
    let (mut found, mut nxdomain) = (false, false);
    for key in &p.question {
        if let Some(id) = m.machine_by_name(key.name()) {
            found = true;
            let Some(family) = key.address_family() else {
                continue;
            };
            let known = addresses.take().filter(|(other, _)| *other == id);
            let (_, l) = addresses.insert(match known {
                Some(known) => known,
                None => (id, machine_get_addresses(&m[id])?),
            });
            for a in l.iter().filter(|a| a.family() == family) {
                let rr = address_record(&m[id].name, a)?;
                if !answer.contains(&rr) {
                    answer.push(rr);
                }
            }
        }

        // A name below that of a machine?
        let mut q = key.name();
        while !nxdomain && !dns_label_unescape(&mut q, DnsLabelFlags::empty())?.is_empty() {
            nxdomain = m.machine_by_name(q).is_some();
        }
    }

    if !found {
        // The subtree of a machine is ours, and there is nothing in it.
        return if nxdomain {
            link.reply(Builder::new().integer("rcode", DNS_RCODE_NXDOMAIN))
        } else {
            // To be looked up as usual.
            link.reply(())
        };
    }
    link.reply(
        Builder::new()
            .integer("rcode", DNS_RCODE_SUCCESS)
            .pair("answer", answer),
    )
}

fn on_resolve_hook_disconnect(m: &mut Manager, link: &Link) {
    m.query_filter_subscriptions
        .retain(|other| !other.is_same(link));
}

pub fn manager_varlink_init_resolve_hook(m: &mut Manager) -> Result<AttachedServer<Manager>> {
    let s = varlink_server_new(ServerFlags::ACCOUNT_UID | ServerFlags::INHERIT_USERDATA);
    s.set_description("varlink-resolve-hook");
    s.add_interface(&VL_INTERFACE_IO_SYSTEMD_RESOLVE_HOOK)
        .map_err(|e| {
            log_error_errno!(e, "Failed to add Resolve.Hook interface to varlink server")
        })?;
    s.bind_method_many(&[
        (
            "io.systemd.Resolve.Hook.QueryFilter",
            vl_method_query_filter,
        ),
        (
            "io.systemd.Resolve.Hook.ResolveRecord",
            vl_method_resolve_record,
        ),
    ])
    .map_err(|e| log_error_errno!(e, "Failed to register varlink methods"))?;
    let path = VARLINK_PATH_MACHINED_RESOLVE_HOOK;
    s.listen_address(path, 0o666 | SERVER_MODE_MKDIR_0755)
        .map_err(|e| log_error_errno!(e, "Failed to bind to varlink socket {path}"))?;
    let mut attached = AttachedServer::new(s, 0, Some(on_resolve_hook_disconnect));
    attached
        .watch_sockets(&mut m.daemon.event)
        .map_err(|e| log_error_errno!(e, "Failed to attach varlink connection to event loop"))?;
    Ok(attached)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records() {
        let a = LocalAddress {
            ifindex: 1,
            scope: 0,
            address: "10.0.0.1".parse().unwrap(),
        };
        assert_eq!(
            address_record("foo", &a).unwrap().to_string(),
            "{\"rr\":{\"key\":{\"class\":1,\"type\":1,\"name\":\"foo\"},\"address\":[10,0,0,1]},\
             \"raw\":\"A2ZvbwAAAQABAAAAAAAECgAAAQ==\"}"
        );
    }

    #[test]
    fn questions() {
        let parse = |s: &str| {
            let mut q = Vec::new();
            let v: Value = sd_basic::json::parse(s, sd_basic::json::ParseFlags::empty()).unwrap();
            dispatch_question("question", &v, DispatchFlags::empty(), &mut q).map(|()| q)
        };
        let q = parse(
            r#"[{"key":{"type":1,"name":"foo"}},{"key":{"class":1,"type":1,"name":"FOO."}}]"#,
        )
        .unwrap();
        assert_eq!(
            q,
            [DnsResourceKey {
                class: 1,
                type_: 1,
                name: Some("foo".into())
            }]
        );
        assert!(parse(r#"[{"key":{"type":1}}]"#).is_err() && parse("1").is_err());
        assert_eq!(
            parse(r#"[{"key":{"type":1,"name":"a..b"}}]"#),
            Err(Errno::EINVAL).or(Err(Errno::EBADMSG))
        );
    }
}
