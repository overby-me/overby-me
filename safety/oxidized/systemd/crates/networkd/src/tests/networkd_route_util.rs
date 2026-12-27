//! What test-network.c has about route tables, and the names of numbers.

use super::*;
use crate::networkd_manager::manager_new;

fn parse(m: &mut Manager, rvalue: &str) {
    let c = ParseContext {
        unit: Some("manager"),
        filename: "filename",
        line: 1,
        section: Some("section"),
        section_line: 1,
        lvalue: "RouteTable",
        ltype: 0,
        rvalue,
    };
    config_parse_route_table_names(&c, m).unwrap();
}

fn check(m: &Manager, name: &str, number: u32) {
    if !matches!(name, "default" | "main" | "local") {
        assert_eq!(
            m.route_table_names_by_number
                .get(&number)
                .map(String::as_str),
            Some(name)
        );
        assert_eq!(m.route_table_numbers_by_name.get(name), Some(&number));
    }
    assert_eq!(
        manager_get_route_table_to_string(m, number, true),
        format!("{name}({number})")
    );
    assert_eq!(manager_get_route_table_to_string(m, number, false), name);
    let from_string =
        |s: &str| manager_get_route_table_from_string(&m.route_table_numbers_by_name, s);
    assert_eq!(from_string(name), Ok(number));
    assert_eq!(from_string(&number.to_string()), Ok(number));
}

#[test]
fn route_tables() {
    let mut m = manager_new(true).unwrap();
    parse(&mut m, "hoge:123 foo:456 aaa:111");
    parse(&mut m, "bbb:11111 ccc:22222");
    parse(&mut m, "ddd:22222");
    for (name, number) in [
        ("hoge", 123),
        ("foo", 456),
        ("aaa", 111),
        ("bbb", 11111),
        ("ccc", 22222),
    ] {
        check(&m, name, number);
    }
    assert!(!m.route_table_numbers_by_name.contains_key("ddd"));
    // The same again is fine, another number is not.
    parse(&mut m, "hoge:123 foo:457");
    check(&m, "foo", 456);

    let predefined = [("default", 253), ("main", 254), ("local", 255)];
    predefined
        .iter()
        .for_each(|(name, number)| check(&m, name, *number));

    parse(&mut m, "");
    // Invalid pairs
    parse(&mut m, "main:123 default:333 local:999");
    parse(&mut m, "xxx:253 yyy:254 local:255");
    parse(&mut m, "1234:321 :567 hoge:foo aaa:-888");
    parse(&mut m, "zero:0 nothing");
    assert!(m.route_table_names_by_number.is_empty() && m.route_table_numbers_by_name.is_empty());
    predefined
        .iter()
        .for_each(|(name, number)| check(&m, name, *number));

    assert_eq!(manager_get_route_table_to_string(&m, 0, true), "0");
    assert_eq!(
        manager_get_route_table_from_string(&m.route_table_numbers_by_name, "0"),
        Err(Errno::ERANGE)
    );
}

#[test]
fn names() {
    for (number, name) in ROUTE_TYPE_TABLE {
        assert_eq!(
            (route_type_to_string(*number), route_type_from_string(name)),
            (Some(*name), Some(*number))
        );
    }
    assert_eq!(
        (route_type_to_string(0), route_type_from_string("1")),
        (None, None)
    );

    let by_name = |s: &str| (route_scope_from_string(s), route_protocol_from_string(s));
    assert_eq!(by_name("link"), (Some(RT_SCOPE_LINK), None));
    assert_eq!(by_name("boot"), (None, Some(RTPROT_BOOT)));
    assert_eq!(by_name("255"), (Some(255), Some(255)));
    assert_eq!(by_name("256"), (None, None));
    assert_eq!(
        (route_scope_to_string(253), route_scope_to_string(7)),
        ("link".into(), "7".into())
    );
    assert_eq!(
        (
            route_protocol_to_string(16),
            route_protocol_full_to_string(16)
        ),
        ("16".into(), "dhcp".into())
    );

    assert_eq!(route_flags_to_string(0), "");
    assert_eq!(
        route_flags_to_string(RTNH_F_ONLINK | RTNH_F_DEAD | 1 << 20),
        "dead,onlink"
    );
}
