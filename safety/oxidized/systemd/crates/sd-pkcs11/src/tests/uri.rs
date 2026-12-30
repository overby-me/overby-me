//! The cases of p11-kit's test-uri.c and test-url.c, by their names there. Five of test-uri.c are for functions that are not here: matching of
//! modules, versions and attributes, the setter of the flag for unknown parts, and freeing NULL.

use crate::uri::{UriError, Writer, percent_decode};
use crate::*;

fn parse(s: &str) -> Uri {
    Uri::parse(s, For::ANY).unwrap()
}

fn space<const N: usize>(s: &str) -> [u8; N] {
    let mut t = [b' '; N];
    t[..s.len()].copy_from_slice(s.as_bytes());
    t
}

fn token(label: &str, model: &str) -> CK_TOKEN_INFO {
    // SAFETY: the structure is plain data.
    let mut t = unsafe { std::mem::zeroed::<CK_TOKEN_INFO>() };
    (t.label, t.model) = (space(label), space(model));
    t
}

fn encode(value: &[u8]) -> String {
    let mut w = Writer::new();
    w.encoded("id", value, true);
    w.out
}

#[test]
fn url_decode() {
    let ok = |s: &str| percent_decode(s.as_bytes()).unwrap();
    assert_eq!(ok("%54%45%53%54%00"), b"TEST\0");
    assert_eq!(ok("%54%45"), b"TE");
    assert_eq!(ok("%54est%00"), b"Test\0");
    for s in ["%54%45%53%5", "%54%45%53%", "%54%XX%53%54%00", "%+1"] {
        assert_eq!(percent_decode(s.as_bytes()), None, "{s}");
    }
}

#[test]
fn url_encode() {
    assert_eq!(encode(b"TEST\0"), "pkcs11:id=%54%45%53%54%00");
    assert_eq!(encode(b",.:;\0"), "pkcs11:id=%2C%2E%3A%3B%00");
}

#[test]
fn parse_and_case_insensitive() {
    for s in ["pkcs11:", "PKCS11:", "PkCs11:"] {
        let uri = Uri::parse(s, For::MODULE).unwrap();
        assert_eq!(uri.format(For::ANY), "pkcs11:");
        assert!(uri.attributes().is_empty());
    }
}

#[test]
fn errors() {
    use UriError::*;
    let cases = [
        ("http:\\example.com\test", For::ANY, BadScheme),
        ("pkcs11", For::ANY, BadScheme),
        ("", For::ANY, BadScheme),
        ("pkcs11:object=Test%", For::OBJECT, BadEncoding),
        ("pkcs11:object=T%xxest", For::OBJECT, BadEncoding),
        ("pkcs11:token=Token%", For::TOKEN, BadEncoding),
        ("pkcs11:token", For::ANY, BadSyntax),
        ("pkcs11:=x", For::ANY, BadSyntax),
        ("pkcs11:a=b;;c", For::ANY, BadSyntax),
        (
            "pkcs11:library-description=Library%",
            For::MODULE,
            BadEncoding,
        ),
        ("pkcs11:?pin-value=blahblah%2", For::ANY, BadEncoding),
        ("pkcs11:?module-name=blahblah%2", For::ANY, BadEncoding),
        ("pkcs11:slot-id=123^456", For::ANY, BadSyntax),
        ("pkcs11:slot-id=", For::ANY, BadSyntax),
        ("pkcs11:slot-id=9223372036854775808", For::ANY, BadSyntax),
        ("pkcs11:?Vendor=x", For::ANY, Unexpected),
        ("pkcs11:?&", For::ANY, BadSyntax),
    ];
    for (s, what, e) in cases {
        assert_eq!(Uri::parse(s, what).unwrap_err(), e, "{s}");
    }
    for version in ["23.", "a.a", ".23", "1000", "2.1000", "255", "", "1.2.3"] {
        let s = format!("pkcs11:library-version={version}");
        let r = Uri::parse(&s, For::MODULE_WITH_VERSION);
        assert_eq!(r.unwrap_err(), BadVersion, "{s}");
    }
}

#[test]
fn messages() {
    assert_eq!(
        UriError::Unexpected.to_string(),
        "Unexpected or internal system error"
    );
    assert_eq!(
        UriError::BadScheme.to_string(),
        "URI scheme must be 'pkcs11:'"
    );
}

#[test]
fn label_and_class() {
    for key in ["object-type", "type", "objecttype"] {
        let uri = parse(&format!("pkcs11:object=Test%20Label;{key}=cert"));
        assert_eq!(uri.attribute(CKA_LABEL).unwrap().value, b"Test Label");
        assert_eq!(
            uri.attribute(CKA_CLASS).unwrap().as_ulong(),
            Some(CKO_CERTIFICATE)
        );
        assert!(uri.has_class());
    }
    let uri = parse("pkcs11:object=;id=;type=cert");
    assert_eq!(uri.attribute(CKA_LABEL).unwrap().value, b"");
    assert_eq!(uri.attribute(CKA_ID).unwrap().value, b"");
    let uri = parse("pkcs11:type=cert");
    assert!(uri.attribute(CKA_LABEL).is_none());
    assert!(uri.attribute(CKA_ID).is_none());
    let uri = Uri::parse("pkcs11:id=%54%45%53%54%00", For::OBJECT).unwrap();
    assert_eq!(uri.attribute(CKA_ID).unwrap().value, b"TEST\0");
}

#[test]
fn classes() {
    let cases = [
        ("private", CKO_PRIVATE_KEY),
        ("secret-key", CKO_SECRET_KEY),
        ("public", CKO_PUBLIC_KEY),
        ("cert", CKO_CERTIFICATE),
        ("data", CKO_DATA),
    ];
    for (name, class) in cases {
        let s = format!("pkcs11:type={name}");
        let uri = parse(&s);
        assert_eq!(uri.attribute(CKA_CLASS).unwrap().as_ulong(), Some(class));
        let mut uri = Uri::default();
        uri.set_class(class);
        assert_eq!(uri.to_string(), s);
    }
    let uri = Uri::parse("pkcs11:type=unknown", For::OBJECT).unwrap();
    assert!(uri.attribute(CKA_CLASS).is_none());
    let mut uri = Uri::default();
    uri.set_class(77);
    assert_eq!(uri.to_string(), "pkcs11:");
}

#[test]
fn texts() {
    let s = "pkcs11:token=Token%20Label;serial=3333;model=Deluxe;manufacturer=Me";
    let uri = Uri::parse(s, For::TOKEN).unwrap();
    let mut t = token("Token Label", "Deluxe");
    (t.serialNumber, t.manufacturerID) = (space("3333"), space("Me"));
    assert!(uri.matches_token(&t));
    assert_eq!(uri.to_string(), Uri::from(&t).to_string());

    let s = "pkc\ns11: lib rary-desc\rrip  \n  tion =The%20Library;\n\n\nlibrary-manufacturer=\rMe";
    let uri = Uri::parse(s, For::MODULE).unwrap();
    assert_eq!(
        uri.to_string(),
        "pkcs11:library-description=The%20Library;library-manufacturer=Me"
    );
    let s = "pkcs11:slot-description=Slot%20Description;slot-manufacturer=Me";
    assert_eq!(Uri::parse(s, For::SLOT).unwrap().to_string(), s);
}

#[test]
fn format_token() {
    assert_eq!(Uri::default().to_string(), "pkcs11:");
    let mut t = token("The Label", "Deluxe");
    (t.serialNumber, t.manufacturerID) = (space("44444"), space("Me"));
    let s = Uri::from(&t).to_string();
    assert_eq!(
        s,
        "pkcs11:model=Deluxe;manufacturer=Me;serial=44444;token=The%20Label"
    );
    assert!(Uri::parse(&s, For::TOKEN).unwrap().matches_token(&t));
    // Not given at all, and empty
    t.serialNumber = [0; 16];
    assert!(!Uri::from(&t).to_string().contains("serial="));
    t.serialNumber = [b' '; 16];
    assert!(Uri::from(&t).to_string().contains("serial=;token="));
}

#[test]
fn format_module_and_slot() {
    let mut i = CK_INFO {
        cryptokiVersion: CK_VERSION::default(),
        manufacturerID: [0; 32],
        flags: 0,
        libraryDescription: space("The Description"),
        libraryVersion: CK_VERSION {
            major: 2,
            minor: 10,
        },
    };
    assert_eq!(
        Uri::from(&i).to_string(),
        "pkcs11:library-description=The%20Description;library-version=2.10"
    );
    i.libraryVersion = CK_VERSION {
        major: 255,
        minor: 255,
    };
    assert!(!Uri::from(&i).to_string().contains("version"));
    let s = CK_SLOT_INFO {
        slotDescription: space("The Slot Description"),
        manufacturerID: space("Me"),
        flags: 0,
        hardwareVersion: CK_VERSION::default(),
        firmwareVersion: CK_VERSION::default(),
    };
    assert_eq!(
        Uri::from(&s).to_string(),
        "pkcs11:slot-description=The%20Slot%20Description;slot-manufacturer=Me"
    );
}

#[test]
fn library_version() {
    for (s, expected) in [("2.101", "2.101"), ("23", "23.0")] {
        let s = format!("pkcs11:library-version={s}");
        let uri = Uri::parse(&s, For::MODULE_WITH_VERSION).unwrap();
        assert_eq!(
            uri.to_string(),
            format!("pkcs11:library-version={expected}")
        );
    }
}

#[test]
fn unrecognized() {
    let t = token("x", "a-value-that-is");
    for s in [
        "pkcs11:x-blah=some-value",
        "pkcs11:model=a-value-that-is-too-long-for-the-field-that-it-goes-with",
        "pkcs11:type=unknown",
    ] {
        assert!(!parse(s).matches_token(&t), "{s}");
    }
    assert!(parse("pkcs11:?x-blah=some-value").matches_token(&t));
}

#[test]
fn match_token() {
    let uri = parse("pkcs11:model=Giselle");
    assert!(uri.matches_token(&token("A label", "Giselle")));
    assert!(uri.matches_token(&token("Another label", "Giselle")));
    assert!(!uri.matches_token(&token("Another label", "Zoolander")));
    // An empty text only matches an empty one.
    assert!(!parse("pkcs11:token=").matches_token(&token("A label", "x")));
}

#[test]
fn attributes() {
    let mut uri = Uri::default();
    assert!(uri.attributes().is_empty());
    uri.set_attribute(CKA_LABEL, b"Test");
    uri.set_attribute(CKA_LABEL, b"Kablooey");
    uri.set_class(CKO_DATA);
    uri.set_attribute(CKA_ID, b"HELLO");
    assert_eq!(
        uri.attributes(),
        [
            Attribute::new(CKA_LABEL, b"Kablooey"),
            Attribute::ulong(CKA_CLASS, CKO_DATA),
            Attribute::new(CKA_ID, b"HELLO"),
        ]
    );
    let s = uri.to_string();
    assert_eq!(s, "pkcs11:id=%48%45%4C%4C%4F;object=Kablooey;type=data");
    assert_eq!(parse(&s).to_string(), s);
}

#[test]
fn query() {
    let cases = [
        // What stands there, and how it is written
        ("?pin-source=%7Cmy-pin-file", "?pin-source=%7Cmy-pin-file"),
        ("?pinfile=blah%2Fblah", "?pin-source=blah%2Fblah"),
        ("pin-value=1;token=x", "token=x?pin-value=1"),
        (
            "?pin-value=1%2A%26%23%25%26%40%28",
            "?pin-value=1%2A%26%23%25%26%40%28",
        ),
        (
            "?module-path=%2Fmy-module-path&module-name=123456",
            "?module-name=123456&module-path=%2Fmy-module-path",
        ),
        ("?bbb=zzz&aaa=xxx&aaa=yyy", "?aaa=xxx&aaa=yyy&bbb=zzz"),
        ("?my-query=1&", "?my-query=1"),
        ("slot-id=67890?", "slot-id=67890"),
        // The second semicolon starts the query for C as well.
        ("token=x;;aaa=1", "token=x?aaa=1"),
        ("?pin-value=a%00b", "?pin-value=a"),
    ];
    for (s, expected) in cases {
        let s = format!("pkcs11:{s}");
        assert_eq!(parse(&s).to_string(), format!("pkcs11:{expected}"), "{s}");
    }
}
