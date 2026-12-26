use super::*;

#[test]
fn single_members_can_be_set_and_unset() {
    let mut b = Bitmap::new();
    for n in [0, 1, 256] {
        assert!(!b.is_set(n));
    }
    assert!(b.is_clear());
    for n in [0, 1, 256] {
        b.set(n).unwrap();
        assert!(b.is_set(n));
        assert!(!b.is_clear());
        b.unset(n);
        assert!(!b.is_set(n));
        assert!(b.is_clear());
    }
    b.set(32).unwrap();
    b.unset(0);
    assert!(b.is_set(32));
    b.unset(32);
    assert_eq!(b.set(u32::MAX), Err(Errno::ERANGE));
}

#[test]
fn iterates_in_ascending_order() {
    let mut b = Bitmap::new();
    assert_eq!(b.iter().count(), 0);
    for n in [256, 0, 1] {
        b.set(n).unwrap();
    }
    assert_eq!(b.iter().collect::<Vec<_>>(), [0, 1, 256]);
}

#[test]
fn equality_ignores_the_size() {
    let mut b = Bitmap::new();
    for n in [0, 1, 256] {
        b.set(n).unwrap();
    }
    let b2 = b.clone();
    assert_eq!(b, b2);
    b.clear();
    assert!(b.is_clear());
    assert_ne!(b, b2);

    let mut b2 = Bitmap::new();
    b.set(0).unwrap();
    b.unset(0);
    assert_eq!(b, b2);
    b.set(1).unwrap();
    b.clear();
    assert_eq!(b, b2);
    b.set(0).unwrap();
    b2.set(0).unwrap();
    assert_eq!(b, b2);
    b.set(200).unwrap();
    assert_ne!(b2, b);
    b.unset(200);
    assert_eq!(b2, b);
}
