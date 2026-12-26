use super::*;
use std::fmt::Write;

fn check(c: &CpuSet, n: usize, list: &str, ranges: &str, mask: &str) {
    assert!(c.is_set());
    assert_eq!(cpu_set_count(c), n);
    assert_eq!(cpu_set_to_string(c), list);
    assert_eq!(cpu_set_to_range_string(c), ranges);
    assert_eq!(cpu_set_to_mask_string(c), mask);
}

#[test]
fn parse() {
    let empty = CpuSet::default();
    assert!(!empty.is_set());
    assert_eq!(cpu_set_to_string(&empty), "");
    assert_eq!(cpu_set_to_range_string(&empty), "");
    assert_eq!(cpu_set_to_mask_string(&empty), "0");

    let one = |s: &str, n, list: &str, ranges: &str, mask: &str| {
        check(&parse_cpu_set(s).unwrap(), n, list, ranges, mask);
    };
    one("0", 1, "0", "0", "1");
    one("1 2 4", 3, "1 2 4", "1-2 4", "16");
    one(
        "0 1 2 3 8 9 10 11",
        8,
        "0 1 2 3 8 9 10 11",
        "0-3 8-11",
        "f0f",
    );
    one("8 '9' 10 \"11\"", 4, "8 9 10 11", "8-11", "f00");
    one(
        "0,1,2,3 8,9,10,11",
        8,
        "0 1 2 3 8 9 10 11",
        "0-3 8-11",
        "f0f",
    );
    one(
        "0, 1, 2, 3, 4, 5, 6, 7, 63, ",
        9,
        "0 1 2 3 4 5 6 7 63",
        "0-7 63",
        "80000000,000000ff",
    );
    one("0-3,8-11", 8, "0 1 2 3 8 9 10 11", "0-3 8-11", "f0f");
    one(
        "36-39,44-47",
        8,
        "36 37 38 39 44 45 46 47",
        "36-39 44-47",
        "f0f0,00000000",
    );
    one(
        "64-71",
        8,
        "64 65 66 67 68 69 70 71",
        "64-71",
        "ff,00000000,00000000",
    );
    one("0-3  8-11, ", 8, "0 1 2 3 8 9 10 11", "0-3 8-11", "f0f");
    one("0-7 4-11", 12, "0 1 2 3 4 5 6 7 8 9 10 11", "0-11", "fff");
    one("0,2 4-11", 10, "0 2 4 5 6 7 8 9 10 11", "0 2 4-11", "ff5");
    assert_eq!(parse_cpu_set("3-0"), Err(Errno::EINVAL));
    assert_eq!(parse_cpu_set("0 1 2 3 garbage"), Err(Errno::EINVAL));
    assert_eq!(parse_cpu_set("0-3 8-garbage"), Err(Errno::EINVAL));
    assert_eq!(parse_cpu_set("0 1 2 3 \"4 5 6 7 "), Err(Errno::EINVAL));
}

#[test]
fn largest() {
    let list: Vec<_> = (8000..8192).map(|i| i.to_string()).collect();
    let mask: Vec<_> = (0..256)
        .map(|i| if i < 6 { "ffffffff" } else { "00000000" })
        .collect();
    check(
        &parse_cpu_set("8000-8191").unwrap(),
        192,
        &list.join(" "),
        "8000-8191",
        &mask.join(","),
    );
    assert_eq!(parse_cpu_set("8192"), Err(Errno::ERANGE));
}

#[test]
fn setting() {
    let mut c = CpuSet::default();
    let at = SyntaxLocation::default();
    assert!(config_parse_cpu_set(at, "CPUAffinity", "1 3", &mut c));
    check(&c, 2, "1 3", "1 3", "a");
    assert!(config_parse_cpu_set(at, "CPUAffinity", "4", &mut c));
    check(&c, 3, "1 3 4", "1 3-4", "1a");
    assert!(config_parse_cpu_set(at, "CPUAffinity", "9-8 x 5", &mut c));
    check(&c, 4, "1 3 4 5", "1 3-5", "3a");
    assert!(config_parse_cpu_set(at, "CPUAffinity", "", &mut c));
    assert!(!c.is_set());
}

#[test]
fn dbus() {
    let c = parse_cpu_set("1 3 8 100-200").unwrap();
    let mut list = "1 3 8".to_owned();
    (100..=200).for_each(|i| write!(list, " {i}").unwrap());
    check(
        &c,
        104,
        &list,
        "1 3 8 100-200",
        "1ff,ffffffff,ffffffff,fffffff0,00000000,00000000,0000010a",
    );
    let expected = b"\x0A\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\xF0\xFF\xFF\xFF\
                     \xFF\xFF\xFF\xFF\xFF\xFF\xFF\xFF\xFF\x01\x00\x00\x00\x00\x00\x00";
    let bytes = cpu_set_to_dbus(&c);
    assert_eq!(bytes, expected);
    assert_eq!(bytes.len(), c.allocated());
    assert_eq!(cpu_set_from_dbus(&bytes), Ok(c.clone()));
    assert_eq!(cpu_set_from_dbus(&bytes[..26]), Ok(c));
    assert!(!cpu_set_from_dbus(&[]).unwrap().is_set());
    assert_eq!(cpu_set_from_dbus(&[0; 1025]), Err(Errno::ERANGE));
}

#[test]
fn add() {
    let mut c = CpuSet::default();
    for i in 0..8192 {
        cpu_set_add(&mut c, i).unwrap();
    }
    assert_eq!(cpu_set_count(&c), 8192);
    assert_eq!(cpu_set_add(&mut c, 8192), Err(Errno::ERANGE));
    assert_eq!(cpu_set_add(&mut c, usize::MAX), Err(Errno::ERANGE));
    let mut c = CpuSet::default();
    assert_eq!(cpu_set_add_range(&mut c, 0, 8192), Err(Errno::ERANGE));
    assert_eq!(cpu_set_add_range(&mut c, 0, usize::MAX), Err(Errno::ERANGE));
    cpu_set_add_range(&mut c, 0, 0).unwrap();
    assert_eq!(c.allocated(), 8);
    cpu_set_add_range(&mut c, 0, 8191).unwrap();
}

#[test]
fn this_machine() {
    let n = cpus_in_affinity_mask().unwrap();
    assert!(n >= 1);
    assert!(cpus_online().unwrap() >= 1);
    let mut all = CpuSet::default();
    cpu_set_add_all(&mut all).unwrap();
    assert!(cpu_set_count(&all) >= n);
}
