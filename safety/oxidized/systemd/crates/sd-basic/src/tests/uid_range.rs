use super::*;

/// As (start, nr) pairs.
fn entries(p: &UidRange) -> Vec<(uid_t, uid_t)> {
    p.entries.iter().map(|e| (e.start, e.nr)).collect()
}

fn range(strings: &[&str]) -> UidRange {
    let mut p = UidRange::default();
    strings
        .iter()
        .for_each(|s| uid_range_add_str(&mut p, s).unwrap());
    p
}

#[test]
fn add_and_cover() {
    let mut p = UidRange::default();
    assert!(uid_range_covers(&p, 0, 0));
    for (start, nr) in [(0, 1), (100, u32::MAX), (u32::MAX, 1), (u32::MAX - 10, 11)] {
        assert!(!uid_range_covers(&p, start, nr));
    }
    assert!(uid_range_is_empty(&p));
    assert_eq!(
        (
            uid_range_entries(&p),
            uid_range_size(&p),
            uid_range_base(&p)
        ),
        (0, 0, UID_INVALID)
    );

    uid_range_add_str(&mut p, "500-999").unwrap();
    assert_eq!(entries(&p), [(500, 500)]);
    assert_eq!((uid_range_size(&p), uid_range_base(&p)), (500, 500));
    for (uid, contained) in [(499, false), (500, true), (999, true), (1000, false)] {
        assert_eq!(uid_range_contains(&p, uid), contained);
    }
    for (start, nr) in [
        (100, 150),
        (400, 200),
        (499, 1),
        (999, 2),
        (1000, 1),
        (1000, 100),
        (1001, 100),
    ] {
        assert!(!uid_range_covers(&p, start, nr));
    }
    for (start, nr) in [(500, 1), (501, 10), (999, 1)] {
        assert!(uid_range_covers(&p, start, nr));
    }
    assert_eq!(uid_range_next_lower(&p, UID_INVALID), Ok(999));
    assert_eq!(uid_range_next_lower(&p, 999), Ok(998));
    assert_eq!(uid_range_next_lower(&p, 501), Ok(500));
    assert_eq!(uid_range_next_lower(&p, 500), Err(Errno::EBUSY));

    for (s, expected) in [
        ("1000", vec![(500, 501)]),
        ("30-40", vec![(30, 11), (500, 501)]),
        ("60-70", vec![(30, 11), (60, 11), (500, 501)]),
        ("20-2000", vec![(20, 1981)]),
        ("2002", vec![(20, 1981), (2002, 1)]),
        ("2001", vec![(20, 1983)]),
    ] {
        uid_range_add_str(&mut p, s).unwrap();
        assert_eq!(entries(&p), expected, "{s}");
    }
    assert_eq!(uid_range_add(&mut p, 1, u32::MAX), Err(Errno::ERANGE));
}

#[test]
fn load_userns() {
    use UidRangeUsernsMode::{GidOutside, UidInside, UidOutside};
    match uid_range_load_userns(None, UidInside) {
        Err(Errno::EOPNOTSUPP | Errno::ENOSYS) => return,
        p => {
            let p = p.unwrap();
            assert!(uid_range_contains(&p, nix::unistd::getuid().as_raw()));
            if crate::virt::running_in_userns() == Ok(false) {
                assert_eq!(entries(&p), [(0, u32::MAX)]);
                assert!(uid_range_covers(&p, 0, u32::MAX));
                assert_eq!(uid_map_search_root(1, GidOutside), Ok(0));
            }
        }
    }
    use std::os::fd::AsFd;
    let own = std::fs::File::open("/proc/self/ns/user").unwrap();
    assert_eq!(
        uid_range_load_userns_by_fd(own.as_fd(), UidInside),
        uid_range_load_userns(None, UidInside)
    );
    assert_eq!(
        uid_range_translate_userns_fd(own.as_fd(), UidOutside, 0),
        Ok(0)
    );

    let path = std::env::temp_dir().join(format!("test-uid-range-{}", std::process::id()));
    std::fs::write(&path, "0 0 20\n100 0 20\n").unwrap();
    let load = |mode| uid_range_load_userns(path.to_str(), mode).unwrap();
    assert_eq!(entries(&load(UidInside)), [(0, 20), (100, 20)]);
    assert_eq!(entries(&load(UidOutside)), [(0, 20)]);
    std::fs::write(&path, "0 0\n").unwrap();
    assert_eq!(
        uid_range_load_userns(path.to_str(), UidInside),
        Err(Errno::EBADMSG)
    );
    std::fs::remove_file(path).unwrap();
}

#[test]
fn coalesce() {
    let overlapping = |starts: &[u32]| {
        let mut p = UidRange::default();
        for start in starts {
            uid_range_add_internal(&mut p, *start, 10, false).unwrap();
            uid_range_add_internal(&mut p, start + 5, 10, false).unwrap();
        }
        assert_eq!(p.entries.len(), 2 * starts.len());
        uid_range_add_internal(&mut p, 100, 1, true).unwrap();
        entries(&p)
    };
    let up: Vec<_> = (0..10).map(|i| i * 10).collect();
    let down: Vec<_> = (0..10).map(|i| (10 - i) * 10).collect();
    assert_eq!(overlapping(&up), [(0, 105)]);
    assert_eq!(overlapping(&down), [(10, 105)]);
    assert_eq!(overlapping(&[up, down].concat()), [(0, 115)]);
}

#[test]
fn clip() {
    let one = |strings: &[&str], min, max, expected: &[(u32, u32)]| {
        let mut p = range(strings);
        uid_range_clip(&mut p, min, max).unwrap();
        assert_eq!(entries(&p), expected);
    };
    one(
        &["100-199", "300-399", "500-599"],
        0,
        1000,
        &[(100, 100), (300, 100), (500, 100)],
    );
    one(&["100-199", "300-399", "500-599"], 200, 499, &[(300, 100)]);
    one(&["100-199"], 150, 180, &[(150, 31)]);
    one(&["100-199"], 500, 600, &[]);
    one(&["100-199"], 0, u32::MAX, &[(100, 100)]);
    one(
        &["100-199", "500-599"],
        150,
        u32::MAX,
        &[(150, 50), (500, 100)],
    );
    assert_eq!(
        uid_range_clip(&mut range(&["100-199"]), 200, 100),
        Err(Errno::EINVAL)
    );
}

#[test]
fn partition() {
    let one = |strings: &[&str], size, expected: &[u32]| {
        let mut p = range(strings);
        uid_range_partition(&mut p, size);
        assert_eq!(
            entries(&p),
            expected
                .iter()
                .map(|start| (*start, size))
                .collect::<Vec<_>>()
        );
    };
    one(&["0-299"], 100, &[0, 100, 200]);
    one(&["0-249"], 100, &[0, 100]);
    one(&["0-49"], 100, &[]);
    one(&["0-199", "1000-1299"], 100, &[0, 100, 1000, 1100, 1200]);
    one(&["0-4", "100-129"], 10, &[100, 110, 120]);
    one(
        &["0-4", "50-69", "200-204", "1000-1029"],
        10,
        &[50, 60, 1000, 1010, 1020],
    );
    one(&["0-199", "1000-1004"], 100, &[0, 100]);
    one(&["100-102"], 1, &[100, 101, 102]);
}

#[test]
fn remove() {
    let mut p = range(&["100-199"]);
    for (start, size, expected) in [
        (150, 0, vec![(100, 100)]),
        (0, 50, vec![(100, 100)]),
        (300, 50, vec![(100, 100)]),
        (100, 10, vec![(110, 90)]),
        (190, 10, vec![(110, 80)]),
        (140, 20, vec![(110, 30), (160, 30)]),
        (0, u32::MAX, vec![]),
    ] {
        uid_range_remove(&mut p, start, size);
        assert_eq!(entries(&p), expected, "{start} {size}");
    }
    let mut p = range(&["100-199", "300-399", "500-599"]);
    uid_range_remove(&mut p, 150, 400);
    assert_eq!(entries(&p), [(100, 50), (550, 50)]);
}

#[test]
fn overlaps() {
    let p = range(&["100-199"]);
    for (start, nr, expected) in [
        (150, 1, true),
        (50, 51, true),
        (50, 49, false),
        (199, 100, true),
        (200, 1, false),
        (150, 0, false),
    ] {
        assert_eq!(uid_range_overlaps(&p, start, nr), expected, "{start} {nr}");
    }
    assert!(uid_range_overlaps(&p, 0, u32::MAX));
    assert!(!uid_range_overlaps(&p, u32::MAX, 5));
}

#[test]
fn translate() {
    let pair = |strings: &[&str]| {
        let mut p = UidRange::default();
        strings
            .iter()
            .for_each(|s| uid_range_add_str_full(&mut p, s, false).unwrap());
        p
    };
    let (o, i) = (pair(&["200-299", "300-399"]), pair(&["100-199", "350-449"]));
    for (outside, inside) in [
        (250, 150),
        (350, 400),
        (200, 100),
        (299, 199),
        (300, 350),
        (399, 449),
    ] {
        assert_eq!(uid_range_translate(&o, &i, outside), Ok(inside));
        assert_eq!(uid_range_translate(&i, &o, inside), Ok(outside));
    }
    for uid in [0, 199, 400] {
        assert_eq!(uid_range_translate(&o, &i, uid), Err(Errno::ESRCH));
    }
    for uid in [0, 99, 200, 349, 450] {
        assert_eq!(uid_range_translate(&i, &o, uid), Err(Errno::ESRCH));
    }
}
