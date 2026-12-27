//! `src/shared/resolve-hook-util.c`: the parameters of `io.systemd.Resolve.Hook`, with as much of the types of DNS as it takes to reply
//! with IPv4 addresses.

use libsystemd_network::dns_domain::{
    DNS_WIRE_FORMAT_HOSTNAME_MAX, dns_name_equal, dns_name_is_valid, dns_name_to_wire_format,
};
use sd_varlink::dispatch_table;
use sd_varlink::json::{
    self, Builder, DispatchField, DispatchFlags, MANDATORY, Value, VariantType,
};

use crate::prelude::*;

const DNS_CLASS_IN: u16 = 1;
pub const DNS_TYPE_A: u16 = 1;
pub const DNS_RCODE_SUCCESS: i32 = 0;
pub const DNS_RCODE_NXDOMAIN: i32 = 3;
const DNS_QUESTION_ITEMS_MAX: usize = 128;

#[derive(Clone, Debug)]
pub struct DnsResourceKey {
    pub class: u16,
    pub type_: u16,
    name: Option<String>,
}

impl DnsResourceKey {
    pub fn name(&self) -> &str {
        self.name.as_deref().unwrap_or_default()
    }
}

impl PartialEq for DnsResourceKey {
    fn eq(&self, other: &Self) -> bool {
        (self.class, self.type_) == (other.class, other.type_)
            && dns_name_equal(self.name(), other.name()) == Ok(true)
    }
}

#[derive(Default)]
pub struct ResolveRecordParameters {
    pub question: Vec<DnsResourceKey>,
}

pub const RESOLVE_RECORD_PARAMETERS_DISPATCH_TABLE: &[DispatchField<ResolveRecordParameters>] = dispatch_table! {
    ResolveRecordParameters;
    "question", VariantType::Array, dns_json_dispatch_question, question, MANDATORY;
};

/// `dns_resource_key_from_json()`
fn dns_json_dispatch_resource_key(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    key: &mut Option<DnsResourceKey>,
) -> Result {
    const TABLE: &[DispatchField<DnsResourceKey>] = dispatch_table! { DnsResourceKey;
        "class", _, json::dispatch_uint16, class, 0;
        "type", _, json::dispatch_uint16, type_, MANDATORY;
        "name", VariantType::String, json::dispatch_string, name, MANDATORY;
    };
    let mut k = DnsResourceKey {
        class: DNS_CLASS_IN,
        type_: 0,
        name: None,
    };
    if json::dispatch(v, TABLE, DispatchFlags::empty(), &mut k).is_err()
        || !dns_name_is_valid(k.name())
    {
        json::json_log(
            flags,
            format_args!("JSON field '{name}' is not a valid resource record key."),
        );
        return Err(Errno::EINVAL);
    }
    *key = Some(k);
    Ok(())
}

fn dns_json_dispatch_question(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    question: &mut Vec<DnsResourceKey>,
) -> Result {
    #[derive(Default)]
    struct Item {
        key: Option<DnsResourceKey>,
    }
    const TABLE: &[DispatchField<Item>] = dispatch_table! { Item;
        "key", VariantType::Object, dns_json_dispatch_resource_key, key, MANDATORY;
    };
    let Some(elements) = v.as_array() else {
        json::json_log(flags, format_args!("JSON field '{name}' is not an array."));
        return Err(Errno::EINVAL);
    };
    if elements.len() > DNS_QUESTION_ITEMS_MAX {
        json::json_log(flags, format_args!("Too many questions in a single query."));
        return Err(Errno::E2BIG);
    }
    let mut keys: Vec<DnsResourceKey> = Vec::new();
    for element in elements {
        let mut item = Item::default();
        json::dispatch(element, TABLE, flags, &mut item)?;
        keys.extend(item.key.filter(|key| !keys.contains(key)));
    }
    *question = keys;
    Ok(())
}

/// A resource record of type A with a lifetime of 0, with the interface it is about.
pub struct AddressRecord {
    pub name: String,
    pub address: Ipv4Addr,
    pub ifindex: i32,
}

impl PartialEq for AddressRecord {
    fn eq(&self, other: &Self) -> bool {
        (self.address, self.ifindex) == (other.address, other.ifindex)
            && dns_name_equal(&self.name, &other.name) == Ok(true)
    }
}

impl AddressRecord {
    /// `dns_resource_record_to_wire_format()`
    fn to_wire_format(&self) -> Result<Vec<u8>> {
        let address = self.address.octets();
        let mut wire = dns_name_to_wire_format(&self.name, DNS_WIRE_FORMAT_HOSTNAME_MAX, false)?;
        wire.extend(DNS_TYPE_A.to_be_bytes());
        wire.extend(DNS_CLASS_IN.to_be_bytes());
        wire.extend(0u32.to_be_bytes());
        wire.extend((address.len() as u16).to_be_bytes());
        wire.extend(address);
        Ok(wire)
    }

    /// An entry of what `dns_answer_to_json()` makes.
    pub fn to_json(&self) -> Result<Value> {
        let key = Builder::new()
            .integer("class", DNS_CLASS_IN)
            .integer("type", DNS_TYPE_A)
            .string("name", self.name.as_str());
        let rr = Builder::new()
            .pair("key", key)
            .byte_array("address", &self.address.octets());
        Ok(Builder::new()
            .pair("rr", rr)
            .base64("raw", &self.to_wire_format()?)
            .build())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records() {
        let rr = AddressRecord {
            name: "foo".into(),
            address: Ipv4Addr::new(10, 0, 0, 1),
            ifindex: 1,
        };
        assert_eq!(
            rr.to_json().unwrap().to_string(),
            "{\"rr\":{\"key\":{\"class\":1,\"type\":1,\"name\":\"foo\"},\"address\":[10,0,0,1]},\
             \"raw\":\"A2ZvbwAAAQABAAAAAAAECgAAAQ==\"}"
        );
    }

    #[test]
    fn questions() {
        let parse = |s: &str| {
            let mut q = Vec::new();
            let v = json::parse(s, json::ParseFlags::empty()).unwrap();
            dns_json_dispatch_question("question", &v, DispatchFlags::empty(), &mut q).map(|()| q)
        };
        let q = parse(
            r#"[{"key":{"type":1,"name":"foo"}},{"key":{"class":1,"type":1,"name":"FOO."}}]"#,
        )
        .unwrap();
        assert_eq!(
            q.iter()
                .map(|k| (k.class, k.type_, k.name()))
                .collect::<Vec<_>>(),
            [(1, 1, "foo")]
        );
        assert_eq!(
            parse(r#"[{"key":{"type":28,"name":"foo"}},{"key":{"type":1,"name":"foo"}}]"#)
                .unwrap()
                .len(),
            2
        );
        assert_eq!(parse("[]").unwrap(), []);
        for invalid in [
            "1",
            r#"[{"key":{"type":1}}]"#,
            r#"[{"key":{"type":1,"name":"a..b"}}]"#,
            "[{}]",
            "[1]",
        ] {
            assert!(parse(invalid).is_err(), "{invalid}");
        }
        let many = format!(
            "[{}]",
            vec![r#"{"key":{"type":1,"name":"foo"}}"#; 129].join(",")
        );
        assert_eq!(parse(&many), Err(Errno::E2BIG));
    }
}
