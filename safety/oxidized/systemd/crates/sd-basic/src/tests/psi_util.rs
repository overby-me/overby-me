use super::*;
use crate::parse_util::{loadavg_decimal_side, loadavg_int_side};

fn read(contents: &str, kind: PressureType) -> Result<ResourcePressure> {
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
    static N: AtomicU32 = AtomicU32::new(0);
    let path = std::env::temp_dir().join(format!(
        "test-psi-{}-{}",
        std::process::id(),
        N.fetch_add(1, Relaxed)
    ));
    std::fs::write(&path, contents).unwrap();
    let r = read_resource_pressure(path.to_str().unwrap(), kind);
    std::fs::remove_file(&path).unwrap();
    r
}

#[test]
fn resource_pressure() {
    use PressureType::{Full, Some as SomeType};
    assert_eq!(
        read_resource_pressure("/verylikelynonexistentpath", SomeType),
        Err(Errno::ENOENT)
    );
    assert_eq!(read("", SomeType), Err(Errno::ENODATA));
    assert_eq!(read("herpdederp\n", SomeType), Err(Errno::ENODATA));
    // Extra fields, extra lines and a missing newline are fine.
    let s = "some avg10=0.22 avg60=0.17 avg300=1.11 total=58761459\n\
             full avg10=0.23 avg60=0.16 avg300=1.08 total=58464525";
    let rp = read(s, SomeType).unwrap();
    assert_eq!(
        (loadavg_int_side(rp.avg10), loadavg_decimal_side(rp.avg10)),
        (0, 22)
    );
    assert_eq!(
        (loadavg_int_side(rp.avg60), loadavg_decimal_side(rp.avg60)),
        (0, 17)
    );
    assert_eq!(
        (loadavg_int_side(rp.avg300), loadavg_decimal_side(rp.avg300)),
        (1, 11)
    );
    assert_eq!(rp.total, 58761459);
    let rp = read(s, Full).unwrap();
    assert_eq!(
        (loadavg_int_side(rp.avg10), loadavg_decimal_side(rp.avg10)),
        (0, 23)
    );
    assert_eq!(
        (loadavg_int_side(rp.avg300), loadavg_decimal_side(rp.avg300)),
        (1, 8)
    );
    assert_eq!(rp.total, 58464525);
    assert!(
        read(
            "some avg10=0.22 avg60=0.17 avg300=1.11 total=58761459 foo=1\nother 1\n",
            SomeType
        )
        .is_ok()
    );
    // Incomplete, garbled and duplicate fields are not.
    assert_eq!(
        read("some avg10=0.22 avg60=0.17 total=58761459\n", SomeType),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        read(
            "some avg10=0.22=55 avg60=0.17=8 avg300=1.11=00 total=58761459=1\n",
            SomeType
        ),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        read(
            "some avg10=0.22 avg60=0.17 avg300=1.11 total=58761459 avg10=0.33\n",
            SomeType
        ),
        Err(Errno::EINVAL)
    );
}
