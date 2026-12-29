use super::*;

const UTF8: Charset = Charset::Utf8;

fn parse(text: &str, type_: AclType) -> (Parsed, u32, Acl) {
    let (mut acl, mut mode) = (Acl::default(), 0);
    let r = acl.parse(&mut mode, text.as_bytes(), type_, &UTF8);
    (r, mode, acl)
}

#[test]
fn text_of_star() {
    let text = "user::rwx,group::r-x,other::r--,user:lisa:rw-:502,group:12:r-x,mask::rwx";
    let (r, mode, acl) = parse(text, AclType::Access);
    assert_eq!((r, mode), (Parsed::All, 0o754));
    let entries = acl.entries(mode, AclType::Access).unwrap();
    let entry = |tag, permset, id| AclEntry { tag, permset, id };
    assert_eq!(
        entries,
        [
            entry(AclTag::UserObj, 7, -1),
            entry(AclTag::GroupObj, 5, -1),
            entry(AclTag::Other, 4, -1),
            entry(AclTag::User, 6, 502),
            entry(AclTag::Group, 5, 12),
            entry(AclTag::Mask, 7, -1),
        ]
    );
    assert!(acl.entries(mode, AclType::Default).is_none());
    assert_eq!(
        acl.to_text(mode, AclType::Access),
        "user::rwx,group::r-x,other::r--,user:502:rw-,group:12:r-x,mask::rwx"
    );
}

#[test]
fn nothing_but_the_mode() {
    let (r, mode, acl) = parse("u::rw,g::r,o::", AclType::Access);
    assert_eq!((r, mode), (Parsed::Some, 0o640));
    assert!(acl.is_empty());
    assert!(acl.entries(mode, AclType::Access).is_none());
}

/// The variants of Solaris, short words, comments, and what is wrong.
#[test]
fn variants() {
    let default = |text| {
        let (r, mode, acl) = parse(text, AclType::Access);
        assert_eq!(r, Parsed::All, "{text}");
        acl.to_text(mode, AclType::Default)
    };
    assert_eq!(default("default:user:7:rw-"), "user:7:rw-");
    assert_eq!(
        default("defaultuser::r-x\nd:g:3:w"),
        "user::r-x,group:3:-w-"
    );
    let (r, mode, _) = parse("other:rwx # all\n# nobody\nmask:r", AclType::Access);
    assert_eq!((r, mode), (Parsed::All, 7));
    for bad in [
        "x",
        "user:5",
        "user::q",
        "mask:x:r",
        "user:99999999999:r",
        "user::r,,",
        " ",
    ] {
        assert_eq!(parse(bad, AclType::Access).0, Parsed::Some, "{bad}");
    }
}

#[test]
fn nfs4_excludes_the_others() {
    let (mut acl, mut mode) = (Acl::default(), 0);
    let nfs4 = b"owner@:rwxp:fd:allow,user:1:r::deny:1";
    assert_eq!(acl.parse_nfs4(nfs4, &UTF8), Parsed::All);
    let posix =
        |acl: &mut Acl, mode: &mut u32, text: &[u8]| acl.parse(mode, text, AclType::Access, &UTF8);
    assert_eq!(posix(&mut acl, &mut mode, b"user::r"), Parsed::All);
    assert_eq!(posix(&mut acl, &mut mode, b"user:1:r"), Parsed::Refused);
    let mut acl = Acl::default();
    assert_eq!(posix(&mut acl, &mut mode, b"user:1:r"), Parsed::All);
    assert_eq!(acl.parse_nfs4(nfs4, &UTF8), Parsed::Refused);
}

#[test]
fn a_second_entry_replaces_the_first() {
    let (r, mode, acl) = parse("user:1:r,user:1:w,user:a:r,user:a:w", AclType::Access);
    assert_eq!(r, Parsed::All);
    assert_eq!(
        acl.to_text(mode, AclType::Access),
        "user::---,group::---,other::---,user:1:-w-,user:0:r--,user:0:-w-"
    );
}

#[test]
fn not_too_many() {
    let mut acl = Acl::default();
    let mut add = |id| {
        let entry = AclEntry {
            tag: AclTag::User,
            permset: 0,
            id,
        };
        acl.add(&mut 0, AclType::Access, entry)
    };
    assert!((0..1 << 16).all(&mut add));
    assert!(add(0));
    assert!(!add(1 << 16));
}
