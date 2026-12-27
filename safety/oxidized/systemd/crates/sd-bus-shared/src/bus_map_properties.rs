//! `src/shared/bus-map-properties.c`: many properties of an object at once, into a structure.
//!
//! ```
//! use sd_bus_shared::{bus_map_properties::*, bus_property};
//! #[derive(Default)]
//! struct Info { id: Option<String>, job: u32, triggers: Vec<String> }
//! static MAP: &[BusPropertiesMap<Info>] = &[
//!     bus_property!("Id", "s", id),
//!     bus_property!("Job", "(uo)", job, bus_map_job_id),
//!     bus_property!("Triggers", "as", triggers),
//! ];
//! ```

use sd_basic::id128::Id128;
use sd_basic::{Errno, Result, log_debug};
use sd_bus::{Bus, BusResult, Decode, Message};

use crate::bus_message_util::bus_message_read_id128;
use crate::bus_util::bus_log_parse_error_debug;

/// Reads the value of the property into the structure.
pub type BusPropertySet<T> = fn(&mut T, member: &str, m: &Message) -> Result;

pub struct BusPropertiesMap<T: 'static> {
    pub member: &'static str,
    /// A property of another type is ignored.
    pub signature: Option<&'static str>,
    pub set: BusPropertySet<T>,
}

/// `(member, signature, field)`, or with a function that takes the field, the member and the message.
/// `(member, signature, => function)` is for one that wants the whole structure.
#[macro_export]
macro_rules! bus_property {
    ($member:expr, $signature:expr, => $set:expr) => {
        $crate::bus_map_properties::BusPropertiesMap { member: $member, signature: Some($signature), set: $set }
    };
    ($member:expr, $signature:expr, $($field:ident).+) => {
        $crate::bus_property!($member, $signature, => |t, _, m| {
            $crate::bus_map_properties::MapBasic::map_basic(&mut t.$($field).+, m)
        })
    };
    ($member:expr, $signature:expr, $($field:ident).+, $set:expr) => {
        $crate::bus_property!($member, $signature, => |t, member, m| $set(&mut t.$($field).+, member, m))
    };
}

/// What a property without a function of its own can be stored in.
pub trait MapBasic {
    fn map_basic(&mut self, m: &Message) -> Result;
}

/// An empty string becomes `None`. Object paths are strings here.
impl MapBasic for Option<String> {
    fn map_basic(&mut self, m: &Message) -> Result {
        let s = match m.peek_type()? {
            Some((b'o', _)) => m.read::<sd_bus::ObjectPath>()?.into(),
            _ => m.read::<String>()?,
        };
        *self = (!s.is_empty()).then_some(s);
        Ok(())
    }
}

/// Several properties can go into the same list.
impl MapBasic for Vec<String> {
    fn map_basic(&mut self, m: &Message) -> Result {
        self.extend(m.read_strv()?.into_iter().map(Into::into));
        Ok(())
    }
}

macro_rules! map_basic {
    ($($t:ty)*) => {$(
        impl MapBasic for $t {
            fn map_basic(&mut self, m: &Message) -> Result {
                *self = <$t as Decode>::decode(m)?;
                Ok(())
            }
        }
    )*};
}

map_basic! { bool i32 u32 i64 u64 f64 }

pub fn bus_map_id128(p: &mut Id128, _: &str, m: &Message) -> Result {
    *p = bus_message_read_id128(m)?;
    Ok(())
}

pub fn bus_map_strv_sort(p: &mut Vec<String>, _: &str, m: &Message) -> Result {
    p.map_basic(m)?;
    p.sort();
    Ok(())
}

pub fn bus_map_job_id(p: &mut u32, _: &str, m: &Message) -> Result {
    *p = m.read::<(u32, sd_bus::ObjectPath)>()?.0;
    Ok(())
}

/// Reads an `a{sv}`, properties that are not in the map are skipped.
pub fn bus_message_map_all_properties<T>(
    m: &Message,
    map: &[BusPropertiesMap<T>],
    userdata: &mut T,
) -> Result {
    let r: Result = (|| {
        if !m.enter_container(b'a', Some("{sv}"))? {
            return Err(Errno::ENXIO);
        }
        while m.enter_container(b'e', Some("sv"))? {
            let member = m.read::<&str>()?;
            match map.iter().find(|p| p.member == member) {
                Some(prop) => {
                    let contents = m.peek_type()?.and_then(|(_, c)| c).ok_or(Errno::ENXIO)?;
                    if let Some(expected) = prop.signature
                        && contents != expected
                    {
                        log_debug!(
                            "Unexpected type for property '{member}': expected '{expected}', got '{contents}', ignoring."
                        );
                        m.skip(Some("v"))?;
                    } else {
                        m.enter_container(b'v', Some(&contents))?;
                        (prop.set)(userdata, member, m)?;
                        m.exit_container()?;
                    }
                }
                None => {
                    m.skip(Some("v"))?;
                }
            }
            m.exit_container()?;
        }
        m.exit_container()
    })();
    r.map_err(bus_log_parse_error_debug)
}

/// Returns the reply too, for a caller that wants more of it. It has to rewind it for that.
pub fn bus_map_all_properties<T>(
    bus: &Bus,
    destination: &str,
    path: &str,
    map: &[BusPropertiesMap<T>],
    userdata: &mut T,
) -> BusResult<Message> {
    let reply = bus.call_method(
        Some(destination),
        path,
        Some("org.freedesktop.DBus.Properties"),
        "GetAll",
        &("",),
    )?;
    bus_message_map_all_properties(&reply, map, userdata)?;
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sd_bus::{DictEntry, ObjectPath, Value};

    #[derive(Default)]
    struct Info {
        id: Option<String>,
        description: Option<String>,
        job: u32,
        list: Vec<String>,
        flag: bool,
        wrong: u64,
        members: Vec<String>,
    }

    static MAP: &[BusPropertiesMap<Info>] = &[
        bus_property!("Id", "s", id),
        bus_property!("Description", "s", description),
        bus_property!("Job", "(uo)", job, bus_map_job_id),
        bus_property!("Wants", "as", list),
        bus_property!("Requires", "as", list),
        bus_property!("Flag", "b", flag),
        bus_property!("Wrong", "t", wrong),
        bus_property!("Custom", "u", => |i, member, m| {
            i.members.push(format!("{member}={}", m.read::<u32>()?));
            Ok(())
        }),
    ];

    fn strv(l: &[&str]) -> Value {
        Value::Array("s".into(), l.iter().map(|s| Value::from(*s)).collect())
    }

    #[test]
    fn map_all_properties() {
        let mut m = Message::new_signal("/a", "a.b", "C").unwrap();
        let props = vec![
            DictEntry("Id", Value::from("foo.service")),
            DictEntry("Description", Value::from("")),
            DictEntry("Unknown", strv(&["x"])),
            DictEntry(
                "Job",
                Value::Struct(vec![7u32.into(), ObjectPath::from("/job/7").into()]),
            ),
            DictEntry("Wants", strv(&["b", "c"])),
            DictEntry("Requires", strv(&["a"])),
            DictEntry("Flag", true.into()),
            DictEntry("Wrong", 5u32.into()),
            DictEntry("Custom", 6u32.into()),
        ];
        m.append(&props).unwrap();
        m.seal(1, 0).unwrap();
        m.rewind(true).unwrap();

        let mut i = Info {
            description: Some("old".into()),
            ..Default::default()
        };
        bus_message_map_all_properties(&m, MAP, &mut i).unwrap();
        assert_eq!(i.id.as_deref(), Some("foo.service"));
        assert_eq!(i.description, None);
        assert_eq!(i.job, 7);
        assert_eq!(i.list, ["b", "c", "a"]);
        assert!(i.flag);
        assert_eq!(i.wrong, 0);
        assert_eq!(i.members, ["Custom=6"]);
    }
}
