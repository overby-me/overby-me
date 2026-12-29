use super::{call, connect};
use crate::idl::*;
use crate::json::Value;
use crate::{ERROR_INVALID_PARAMETER, MethodFlags, ReplyFlags, Server, ServerFlags};
use sd_basic::Errno;
use sd_basic::json::json;

const ENUM_TEST: Symbol = enum_type(
    "EnumTest",
    &[
        comment("piff paff"),
        enum_value("foo"),
        comment("waldo"),
        enum_value("bar"),
        comment("crux"),
        enum_value("baz"),
    ],
);

const NESTED_STRUCT_TEST: Symbol =
    struct_type("NestedStructTest", &[comment("miepf"), field("x", INT, 0)]);

const STRUCT_TEST: Symbol = struct_type(
    "StructTest",
    &[
        field("bbb", BOOL, 0),
        field("bbbn", BOOL, NULLABLE),
        field("bbba", BOOL, ARRAY),
        field("bbbna", BOOL, NULLABLE | ARRAY),
        field("bbbm", BOOL, MAP),
        field("bbbnm", BOOL, NULLABLE | MAP),
        comment("more from here"),
        field("iii", INT, 0),
        field("fffna", FLOAT, NULLABLE | ARRAY),
        field("sssm", STRING, MAP),
        field("ooonm", OBJECT, NULLABLE | MAP),
        field("aaa", ANY, 0),
        field_by_type("eee", "EnumTest", 0),
        field_by_type("eeenm", "EnumTest", NULLABLE | MAP),
        field_by_type("nnn", "NestedStructTest", 0),
        field_by_type("nnna", "NestedStructTest", ARRAY),
    ],
);

static XYZ_TEST: Interface = interface(
    "xyz.test",
    &[
        ENUM_TEST,
        NESTED_STRUCT_TEST,
        STRUCT_TEST,
        method(
            "MethodTest",
            &[
                input("x", BOOL, 0),
                input_by_type("y", "EnumTest", 0),
                input_by_type("z", "StructTest", 0),
                output("x", BOOL, 0),
                output_by_type("y", "EnumTest", 0),
                output_by_type("z", "StructTest", 0),
            ],
        ),
        error(
            "ErrorTest",
            &[
                field("x", BOOL, 0),
                field_by_type("y", "EnumTest", 0),
                field_by_type("z", "StructTest", 0),
            ],
        ),
    ],
);

fn round_trip(interface: &'static Interface) {
    for cols in [usize::MAX, 23] {
        varlink_idl_consistent(interface, libc::LOG_ERR).unwrap();
        let text = format_full(interface, FormatFlags::empty(), cols);
        let parsed = parse(&text).unwrap();
        varlink_idl_consistent(parsed, libc::LOG_ERR).unwrap();
        assert_eq!(text, format_full(parsed, FormatFlags::empty(), cols));
    }
}

#[test]
fn parse_and_format() {
    round_trip(&XYZ_TEST);
    round_trip(
        parse(
            "interface quu.waa\n\
             type Fooenum ( a, b, c )\n\
             type Barstruct ( a : (x, y, z), b : (x : int), c: (f, ff, fff), d: object, e : (sub : (subsub: (subsubsub: string, subsubsub2: (iii, ooo)))))",
        )
        .unwrap(),
    );
    round_trip(
        parse(
            "interface quu.waa\n\
             type Foo (a: int)\n\
             type Bar (b: ?(c: Foo, d: (e: []Foo)))\n\
             method Baz(f: (g: Foo)) -> ()\n",
        )
        .unwrap(),
    );

    let e = parse("interface quu.waa\ntype Bar (b: (c: Foo))\n").unwrap_err();
    assert_eq!(e.errno, Errno::ENETUNREACH);
    let e = parse("interface org.freedesktop.Foo\ntype Foo (b: bool, c: foo, c: int)").unwrap_err();
    assert_eq!(e.errno, Errno::ENETUNREACH);
    let e = parse("interface org.freedesktop.Foo\ntype Foo ()").unwrap_err();
    assert_eq!(e.errno, Errno::EBADMSG);
    let e = parse("interface org.freedesktop.Foo\ntype Foo (a, b: int)").unwrap_err();
    assert_eq!((e.errno, e.line, e.column), (Errno::EBADMSG, 2, 16));
}

#[test]
fn names() {
    for (name, valid) in [
        ("", false),
        (",", false),
        (".", false),
        ("-", false),
        ("a", true),
        ("a.a", true),
        ("-.a", false),
        ("-a.a", false),
        ("a-.a", false),
        ("a-a.a", true),
        ("a-a.a-", false),
        ("a-a.-a", false),
        ("a-a.-", false),
        ("a-a.a-a", true),
        ("io.systemd.Foobar", true),
    ] {
        assert_eq!(varlink_idl_interface_name_is_valid(name), valid, "{name}");
    }
    for (name, valid) in [
        ("", false),
        ("_", false),
        ("_foo", false),
        ("Foofoo", true),
        ("Foo", true),
        ("Foo0", true),
        ("0Foo", false),
        ("foo", false),
        ("Foo0foo", true),
        ("bool", false),
        ("int", false),
        ("float", false),
        ("string", false),
        ("object", false),
        ("any", false),
    ] {
        assert_eq!(varlink_idl_symbol_name_is_valid(name), valid, "{name}");
    }
    for (name, valid) in [
        ("", false),
        ("_", false),
        ("_foo", false),
        ("_foo_", false),
        ("foo_", false),
        ("foo_foo", true),
        ("f_o_o_f_o_o", true),
        ("foo__foo", false),
        ("Foofoo", true),
        ("Foo", true),
        ("Foo0", true),
        ("0Foo", false),
        ("foo", true),
        ("Foo0foo", true),
        ("foo0foo", true),
    ] {
        assert_eq!(varlink_idl_field_name_is_valid(name), valid, "{name}");
    }
    for (name, valid) in [
        ("", false),
        ("x", false),
        ("xxx", false),
        ("xxx.xxx", false),
        ("xxx.Xxx", true),
        ("xxx.xxx.XXX", true),
        ("xxx.xxx.0foo", false),
    ] {
        assert_eq!(
            varlink_idl_qualified_symbol_name_is_valid(name),
            valid,
            "{name}"
        );
    }
}

#[test]
fn validate_json() {
    let parsed = parse(
        "interface validate.test\n\
         method Mymethod ( \n\
         # piff   \n\
         a:string,\n\
         #paff\n\
         b:int, c:?bool, d:[]int, e:?[string]bool, f:?(piff, paff), g:(f:float) ) -> ()\n",
    )
    .unwrap();
    round_trip(parsed);

    let symbol = find_symbol(parsed, Some(SymbolType::Method), "Mymethod").unwrap();
    let check = |v: Value| {
        varlink_idl_validate_method_call(parsed, symbol, &v, MethodFlags::empty())
            .map_err(|e| (e.errno, e.bad_field.unwrap()))
    };
    let good = json!({"a": "x", "b": 44, "d": [5, 7, 107], "g": {"f": 0.5}});
    assert_eq!(check(good.clone()), Ok(()));

    let with = |k: &str, x: Value| {
        let mut v = good.clone();
        v[k] = x;
        check(v)
    };
    let medium = |k: &str| Err((Errno::EMEDIUMTYPE, k.to_owned()));
    assert_eq!(with("b", json!("44")), Ok(()));
    assert_eq!(with("f", json!("paff")), Ok(()));
    assert_eq!(with("e", json!({"q": true})), Ok(()));
    assert_eq!(with("a", json!(1)), medium("a"));
    assert_eq!(with("d", json!(1)), medium("d"));
    assert_eq!(with("e", json!({"q": 1})), medium("e"));
    assert_eq!(with("f", json!("puff")), medium("f"));
    assert_eq!(with("g", json!({"f": true})), medium("g"));
    assert_eq!(with("a", Value::NULL), Err((Errno::ENOANO, "a".into())));
    assert_eq!(with("z", json!(1)), Err((Errno::EBUSY, "z".into())));
}

#[test]
fn nesting_is_limited() {
    let one = |depth: usize| {
        let (open, close) = ("a:(".repeat(depth), ")".repeat(depth));
        parse(format!(
            "interface recursive.test\ntype Foo (\n{open}int{close})"
        ))
        .map(|_| ())
    };
    assert!(one(32).is_ok());
    assert!(one(64).is_ok());
    assert!(one(65).is_err());
    assert!(one(20000).is_err());
}

#[test]
fn any_does_not_include_null() {
    static STRICT: Symbol = method(
        "AnyTestStrict",
        &[
            input("foo", ANY, 0),
            input("foo2", ANY, 0),
            input("foo3", ANY, 0),
            input("foo4", ANY, 0),
        ],
    );
    static NULLABLES: Symbol = method(
        "AnyTestNullable",
        &[
            input("foo", ANY, NULLABLE),
            input("foo2", ANY, NULLABLE),
            input("foo3", ANY, NULLABLE),
            input("foo4", ANY, NULLABLE),
        ],
    );
    let v = json!({"foo": "bar", "foo2": 47, "foo3": null, "foo4": true});
    let none = MethodFlags::empty();
    let e = varlink_idl_validate_method_call(&XYZ_TEST, &STRICT, &v, none).unwrap_err();
    assert_eq!(
        (e.errno, e.bad_field.as_deref()),
        (Errno::ENOANO, Some("foo3"))
    );
    assert!(varlink_idl_validate_method_call(&XYZ_TEST, &NULLABLES, &v, none).is_ok());
}

#[test]
fn null_elements_are_refused() {
    static ARRAY_TEST: Symbol = method("ArrayTest", &[input("arr", INT, ARRAY)]);
    static MAP_TEST: Symbol = method("MapTest", &[input("m", STRING, MAP)]);
    let none = MethodFlags::empty();
    let v = json!({"arr": [1, null, 3]});
    let e = varlink_idl_validate_method_call(&XYZ_TEST, &ARRAY_TEST, &v, none).unwrap_err();
    assert_eq!(
        (e.errno, e.bad_field.as_deref()),
        (Errno::EMEDIUMTYPE, Some("arr"))
    );
    let v = json!({"m": {"key1": "value1", "key2": null}});
    let e = varlink_idl_validate_method_call(&XYZ_TEST, &MAP_TEST, &v, none).unwrap_err();
    assert_eq!(
        (e.errno, e.bad_field.as_deref()),
        (Errno::EMEDIUMTYPE, Some("m"))
    );
}

#[test]
fn several_replies_need_a_flag() {
    static MORE: Symbol = method_full("More", SUPPORTS_MORE, &[output("result", STRING, 0)]);
    static NO_MORE: Symbol = method("NoMore", &[output("result", STRING, 0)]);
    let v = json!({"result": "hello"});
    let check =
        |m, flags| varlink_idl_validate_method_reply(&XYZ_TEST, m, &v, flags).map_err(|e| e.errno);
    assert_eq!(check(&MORE, ReplyFlags::CONTINUES), Ok(()));
    assert_eq!(check(&MORE, ReplyFlags::empty()), Ok(()));
    assert_eq!(check(&NO_MORE, ReplyFlags::CONTINUES), Err(Errno::EBADE));
    assert_eq!(check(&NO_MORE, ReplyFlags::empty()), Ok(()));
}

#[test]
fn inconsistent_definitions() {
    macro_rules! check {
        ($($symbol:expr),*) => {{
            static BAD: Interface = interface("a.b", &[$($symbol),*]);
            varlink_idl_consistent(&BAD, libc::LOG_DEBUG)
        }};
    }
    let unclean = Err(Errno::EUCLEAN);
    let twice = Err(Errno::ENOTUNIQ);
    assert_eq!(check!(method("Foo", &[])), Ok(()));
    assert_eq!(check!(method("Foo", &[]), error("Foo", &[])), twice);
    assert_eq!(check!(method("foo", &[])), unclean);
    assert_eq!(check!(symbol_comment("a \u{fffe}")), unclean);
    assert_eq!(check!(interface_comment("a \u{fffe}")), unclean);
    assert_eq!(
        check!(method("Foo", &[comment("a \u{fffe}"), input("a", INT, 0)])),
        unclean
    );
    let e = parse("interface a.b\n# a \u{fffe}\n").unwrap_err();
    assert_eq!((e.errno, e.line, e.column), (Errno::EBADMSG, 2, 2));
    assert_eq!(check!(struct_type("Foo", &[])), unclean);
    assert_eq!(
        check!(struct_type(
            "Foo",
            &[field("a", INT, 0), field("a", INT, 0)]
        )),
        twice
    );
    assert_eq!(
        check!(method("Foo", &[input("a", INT, 0), output("a", INT, 0)])),
        Ok(())
    );
    assert_eq!(check!(method("Foo", &[field("a", INT, 0)])), unclean);
    assert_eq!(check!(struct_type("Foo", &[input("a", INT, 0)])), unclean);
    assert_eq!(check!(struct_type("Foo", &[enum_value("a")])), unclean);
    assert_eq!(check!(enum_type("Foo", &[field("a", INT, 0)])), unclean);
    assert_eq!(
        check!(struct_type("Foo", &[field("a", INT, ARRAY | MAP)])),
        unclean
    );
    assert_eq!(
        check!(struct_type("Foo", &[field_by_type("a", "Bar", 0)])),
        unclean
    );
}

static XYZ: Interface = interface(
    "xyz",
    &[method(
        "TestMethod",
        &[
            input("foo", INT, 0),
            input("bar", INT, 0),
            input("optional", STRING, NULLABLE),
            output("waldo", INT, 0),
            output("quux", INT, 0),
        ],
    )],
);

#[test]
fn servers_validate_calls() {
    let server = Server::<()>::new(ServerFlags::empty());
    server.add_interface(&XYZ).unwrap();
    assert_eq!(server.add_interface(&XYZ), Err(Errno::EEXIST));
    server
        .bind_method("xyz.TestMethod", |_, link, p, _| {
            let (foo, bar) = (p["foo"].as_u64().unwrap(), p["bar"].as_u64().unwrap());
            link.reply(json!({"waldo": foo * bar, "quux": foo + bar}))
        })
        .unwrap();
    let mut client = connect(&server);
    let mut go = |p: Value| call(&server, &mut (), &mut client, "xyz.TestMethod", p);

    for p in [
        json!({"foo": 8, "bar": 9}),
        json!({"foo": 9, "bar": 8, "optional": "pfft"}),
    ] {
        let r = go(p);
        assert_eq!(r.error_id, None);
        assert_eq!(r.parameters, json!({"waldo": 72, "quux": 17}));
    }
    for (p, bad) in [
        (json!({"foo": 8, "bar": 9, "zzz": "pfft"}), "zzz"),
        (json!({"foo": true, "bar": 9}), "foo"),
        (json!({"foo": 8}), "bar"),
    ] {
        let r = go(p);
        assert_eq!(r.error_id.as_deref(), Some(ERROR_INVALID_PARAMETER));
        assert_eq!(r.parameters, json!({"parameter": bad}));
    }
}
