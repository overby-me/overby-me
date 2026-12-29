use super::*;

/// Random copies compared with a simple list of all bytes.
#[test]
fn copies_are_those_of_a_list_that_forgets_nothing() {
    let mut state = 1u64;
    let mut random = |n: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 11) as usize % n
    };
    for (size, block) in [(1, 40), (100, 7), (1000, 300), (70, 1000)] {
        let mut window = Window::new();
        window.reset(size, block, None);
        let mut all: Vec<u8> = Vec::new();
        for _ in 0..3000 {
            let start = all.len();
            let mut b = window.block(block).unwrap();
            for _ in 0..random(10) {
                let n = 1 + random(60);
                let n = random(n.min(b.room()) + 1);
                if all.is_empty() || random(2) == 0 {
                    let data: Vec<u8> = (0..n + random(40)).map(|_| random(256) as u8).collect();
                    b.append_start(&data, n).unwrap();
                    all.extend_from_slice(&data[..n]);
                } else {
                    let max = size.min(all.len());
                    let offset = 1 + random(max).min(random(max));
                    b.copy(offset, n).unwrap();
                    for _ in 0..n {
                        all.push(all[all.len() - offset]);
                    }
                }
            }
            let range = b.written();
            window.commit(range.clone());
            assert!(window.get(range) == &all[start..], "{size} {block}");
        }
        assert!(all.len() > 10 * size);
    }
}

#[test]
fn refuses_what_is_not_there() {
    let mut window = Window::new();
    window.reset(100, 50, None);
    let mut b = window.block(50).unwrap();
    assert_eq!(b.copy(1, 1), None);
    b.append(b"abc").unwrap();
    assert_eq!(b.copy(0, 1), None);
    assert_eq!(b.copy(4, 1), None);
    assert_eq!(b.copy(3, 48), None);
    assert_eq!(b.copy(3, 47), Some(()));
    assert_eq!(b.append_start(b"x", 1), None);
    assert_eq!(b.fill(0, 1), None);

    // Less was announced than there is.
    window.reset(100, 50, Some(60));
    let range = {
        let mut b = window.block(50).unwrap();
        b.fill(1, 50).unwrap();
        b.written()
    };
    window.commit(range);
    assert!(window.block(10).is_some());
    assert!(window.block(11).is_none());
}

/// More than the window has, although it is still in memory.
#[test]
fn a_match_cannot_reach_behind_the_window() {
    let mut window = Window::new();
    window.reset(100, 50, None);
    for _ in 0..4 {
        let mut b = window.block(50).unwrap();
        b.fill(1, 50).unwrap();
        let range = b.written();
        window.commit(range);
    }
    let mut b = window.block(50).unwrap();
    assert_eq!(b.written().start, 0);
    assert_eq!(b.copy(101, 1), None);
    assert_eq!(b.copy(100, 1), Some(()));
}
