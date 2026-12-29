use super::*;

const NONE: u32 = 0;
const CTRL: u32 = EFI_CONTROL_PRESSED;
const ALT: u32 = EFI_ALT_PRESSED;

/// Types into an editor that is `x_max` columns wide. `|` is the cursor in the result, `<` the first column that is visible.
fn edit(line: &str, x_max: usize, keys: &[(u32, u16, char)]) -> String {
    let line: Vec<u16> = line.encode_utf16().collect();
    let mut e = Editor {
        max_len: line.len() + 1023,
        line,
        first: 0,
        cursor: 0,
        clear: 0,
        x_max,
    };
    for (modifiers, scan, c) in keys {
        e.handle(Key {
            modifiers: *modifiers,
            scan: *scan,
            unicode: *c as u16,
        });
        assert!(e.cursor < x_max && e.pos() <= e.line.len(), "the cursor");
    }
    let mut s: Vec<char> = String::from_utf16(&e.line).unwrap().chars().collect();
    s.insert(e.pos(), '|');
    if e.first > 0 {
        s.insert(e.first, '<');
    }
    s.into_iter().collect()
}

fn typed(s: &str) -> Vec<(u32, u16, char)> {
    s.chars().map(|c| (NONE, 0, c)).collect()
}

#[test]
fn moves() {
    let run = |keys: &[(u32, u16, char)]| edit("one  two three", 80, keys);
    let (end, left) = ((NONE, SCAN_END, '\0'), (NONE, SCAN_LEFT, '\0'));
    let (forward, back) = ((NONE, SCAN_DOWN, '\0'), (NONE, SCAN_UP, '\0'));
    assert_eq!(run(&[]), "|one  two three");
    assert_eq!(run(&[left]), "|one  two three");
    assert_eq!(run(&[end]), "one  two three|");
    assert_eq!(run(&[end, (NONE, SCAN_RIGHT, '\0')]), "one  two three|");
    assert_eq!(run(&[end, left, left]), "one  two thr|ee");
    assert_eq!(run(&[end, (CTRL, 0, 'a')]), "|one  two three");
    assert_eq!(run(&[forward]), "one|  two three");
    assert_eq!(run(&[forward, forward]), "one  two| three");
    assert_eq!(run(&[(ALT, 0, 'f'); 9]), "one  two three|");
    assert_eq!(run(&[end, back]), "one  two |three");
    assert_eq!(run(&[end, back, back]), "one  |two three");
    assert_eq!(run(&[end, back, back, back]), "|one  two three");
}

#[test]
fn deletes() {
    let run = |keys: &[(u32, u16, char)]| edit("one  two three", 80, keys);
    let (end, forward) = ((NONE, SCAN_END, '\0'), (NONE, SCAN_DOWN, '\0'));
    assert_eq!(run(&[(NONE, 0, '\x08')]), "|one  two three");
    assert_eq!(
        run(&[end, (NONE, 0, '\x08'), (NONE, 0, '\x08')]),
        "one  two thr|"
    );
    assert_eq!(run(&[(NONE, SCAN_DELETE, '\0')]), "|ne  two three");
    assert_eq!(run(&[end, (NONE, SCAN_DELETE, '\0')]), "one  two three|");
    assert_eq!(run(&[(ALT, 0, 'd')]), "|  two three");
    assert_eq!(run(&[forward, (ALT, 0, 'd')]), "one| three");
    assert_eq!(run(&[end, (CTRL, 0, 'w')]), "one  two |");
    assert_eq!(run(&[end, (CTRL, 0, '\x17'), (CTRL, 0, '\x17')]), "one  |");
    assert_eq!(run(&[forward, (CTRL, 0, 'k')]), "one|");
    assert_eq!(run(&[(CTRL, 0, '\x0b')]), "|");
}

#[test]
fn inserts() {
    assert_eq!(edit("ab", 80, &typed("x─")), "x─|ab");
    // The first line is scrolled when the cursor is in the last column.
    assert_eq!(edit("", 4, &typed("abcdef")), "abc<def|");
    assert_eq!(edit("abcdefgh", 4, &[(NONE, SCAN_END, '\0')]), "abcde<fgh|");
    // Up to 1023 more than there were
    let long = edit("ab", 80, &typed(&"x".repeat(2000)));
    assert_eq!(long.matches('x').count(), 1023);
}

/// Scrolls back when something is deleted in front of what is visible.
#[test]
fn backspace_scrolls() {
    let line: String = ('a'..='z').collect();
    let keys = |n: usize| {
        let mut keys = vec![(NONE, SCAN_END, '\0')];
        keys.extend([(NONE, 0, '\x08')].repeat(n));
        keys
    };
    assert_eq!(edit(&line, 12, &keys(10)), "abcdefghijklmno<p|");
    // At the first column it shows 10 characters more.
    assert_eq!(edit(&line, 12, &keys(11)), "abcde<fghijklmno|");
    assert_eq!(edit(&line, 12, &keys(26)), "|");
    assert_eq!(edit(&line, 12, &keys(30)), "|");
}

#[test]
fn any_keys() {
    let keys = [
        (NONE, SCAN_END, '\0'),
        (NONE, SCAN_LEFT, '\0'),
        (NONE, SCAN_RIGHT, '\0'),
        (NONE, SCAN_UP, '\0'),
        (NONE, SCAN_DOWN, '\0'),
        (NONE, SCAN_HOME, '\0'),
        (NONE, SCAN_DELETE, '\0'),
        (NONE, 0, '\x08'),
        (NONE, 0, ' '),
        (NONE, 0, 'x'),
        (CTRL, 0, 'w'),
        (CTRL, 0, 'k'),
        (ALT, 0, 'd'),
    ];
    let mut n = 1u32;
    for x_max in [11, 12, 20, 40] {
        for _ in 0..200 {
            let keys: Vec<_> = (0..60)
                .map(|_| {
                    n = n.wrapping_mul(1664525).wrapping_add(1013904223);
                    keys[(n >> 16) as usize % keys.len()]
                })
                .collect();
            edit("some words  in   a line that is long", x_max, &keys);
        }
    }
}
