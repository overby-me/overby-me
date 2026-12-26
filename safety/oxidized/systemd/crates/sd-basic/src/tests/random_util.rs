use super::*;

fn check(fill: impl Fn(&mut [u8])) {
    for i in 1..16 {
        let mut buf = [0; 16];
        fill(&mut buf[..i]);
        assert_eq!(buf[i], 0);
    }
    let mut large = vec![0; 100_000];
    fill(&mut large);
    for n in 0..=255u8 {
        let count = large.iter().filter(|b| **b == n).count();
        assert!((200..600).contains(&count), "{n} occurs {count} times");
    }
}

#[test]
fn all_sources() {
    check(random_bytes);
    check(|p| crypto_random_bytes(p).unwrap());
    check(fallback_random_bytes);
}

#[test]
fn fallback_does_not_repeat() {
    let (mut a, mut b) = ([0; 32], [0; 32]);
    fallback_random_bytes(&mut a);
    fallback_random_bytes(&mut b);
    assert_ne!(a, b);
}

#[test]
fn range() {
    for m in 1..200 {
        for _ in 0..5 {
            assert!(random_u64_range(m) < m);
        }
    }
    let mut count = [0; 7];
    for _ in 0..70_000 {
        count[random_u64_range(7) as usize] += 1;
    }
    assert!(
        count.iter().all(|c| (9_000..11_000).contains(c)),
        "{count:?}"
    );
}

#[test]
fn pool_size() {
    assert!((RANDOM_POOL_SIZE_MIN..=RANDOM_POOL_SIZE_MAX).contains(&random_pool_size()));
}
