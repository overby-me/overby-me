use super::*;

#[test]
fn waiting_for_nobody() {
    // As udev would do it, and before we even wait
    let (_, s) = Semaphore::new().unwrap();
    s.add(2, 5).unwrap();
    s.add(-1, 5).unwrap();
    let cookie = Cookie {
        flags: UdevFlags::PRIMARY_SOURCE,
        semaphore: Some((7, s)),
    };
    assert_eq!(cookie.event_nr(), 0x40_0007);
    cookie.wait(true);
}

#[test]
fn nobody_counts_down() {
    let (base, s) = Semaphore::new().unwrap();
    assert!((1..=0xffff).contains(&base));
    s.add(1, 5).unwrap();
    assert_eq!(s.add(0, 0), Err(Errno::EAGAIN));
}

/// What `dmsetup udevcomplete_all` or an administrator may do in the meantime
#[test]
fn removed_by_somebody_else() {
    let (_, s) = Semaphore::new().unwrap();
    drop(Semaphore(s.0));
    assert_eq!(s.add(1, 5), Err(Errno::EINVAL));
}
