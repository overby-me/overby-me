use super::*;
use fuzz_harness::Target;

/// What `cracklib-packer` makes of sorted words, for a computer that starts with the lowest byte or with the highest.
pub fn pack(words: &[&str], big_endian: bool) -> (Vec<u8>, Vec<u8>) {
    let number = |n: u32| {
        if big_endian {
            n.to_be_bytes()
        } else {
            n.to_le_bytes()
        }
    };
    let size = if big_endian { [0, 16] } else { [16, 0] };
    let mut index = [number(MAGIC), number(words.len() as u32)].concat();
    index.extend([size[0], size[1], 0, 0]);
    let mut data = Vec::new();
    for block in words.chunks(16) {
        index.extend(number(data.len() as u32));
        let mut last = "";
        for (i, word) in block.iter().enumerate() {
            let shared = word
                .bytes()
                .zip(last.bytes())
                .take_while(|(a, b)| a == b)
                .count();
            if i == 0 {
                data.extend(word.as_bytes());
            } else {
                data.push(shared as u8);
                data.extend(&word.as_bytes()[shared..]);
            }
            data.push(0);
            last = word;
        }
    }
    (data, index)
}

fn words() -> Vec<String> {
    let mut words: Vec<_> = (0..100).map(|i| format!("word{:o}", i * 7)).collect();
    words.extend(["a", "ab", "b", "zebra"].map(String::from));
    words.sort();
    words
}

#[test]
fn search() {
    let words = words();
    for n in [1, 2, 15, 16, 17, 32, 33, words.len()] {
        let some: Vec<_> = words.iter().take(n).map(String::as_str).collect();
        for big_endian in [false, true] {
            let (data, index) = pack(&some, big_endian);
            let dictionary = Dictionary::new(data, &index).unwrap();
            for word in &words {
                let expected = some.contains(&word.as_str());
                assert_eq!(dictionary.contains(word.as_bytes()), expected, "{n} {word}");
            }
            for other in ["", "\0", "aa", "word", "word99", "zz", "zebr", "zebras"] {
                assert!(!dictionary.contains(other.as_bytes()), "{n} {other}");
            }
        }
    }
}

#[test]
fn damaged_index() {
    let (data, index) = pack(&["a", "b"], false);
    let open = |index: &[u8]| Dictionary::new(data.clone(), index).err();
    assert_eq!(open(&index), None);
    assert_eq!(open(&[]), Some(Errno::EBADMSG));
    assert_eq!(open(&index[..11]), Some(Errno::EBADMSG));
    for (at, byte) in [(0, 0), (4, 0), (8, 8), (9, 1)] {
        let mut index = index.clone();
        index[at] = byte;
        assert_eq!(open(&index), Some(Errno::EBADMSG));
    }
}

/// Nothing but a wrong answer comes of it.
#[test]
fn damaged_data() {
    let words = words();
    let words: Vec<_> = words.iter().map(String::as_str).collect();
    let (data, index) = pack(&words, false);
    let mut seed = 1u64;
    let mut random = |n: usize| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (seed >> 33) as usize % n
    };
    for _ in 0..5000 {
        let (mut data, mut index) = (data.clone(), index.clone());
        for _ in 0..random(4) {
            let i = random(data.len());
            data[i] = random(256) as u8;
            let i = 12 + random(index.len() - 12);
            index[i] = random(256) as u8;
        }
        data.truncate(random(2 * data.len()));
        index.truncate(12 + random(2 * index.len()));
        let dictionary = Dictionary::new(data, &index).unwrap();
        for word in &words {
            dictionary.contains(word.as_bytes());
        }
    }
}

/// Damaged dictionaries, see `fuzz-harness`: the length of the index, the index, and the words.
#[test]
#[ignore = "takes long"]
fn fuzz_dictionary() {
    let words = words();
    let words: Vec<_> = words.iter().map(String::as_str).collect();
    Target::without_corpus("fuzz-dictionary")
        .seeds([false, true].map(|big_endian| {
            let (data, index) = pack(&words, big_endian);
            [&(index.len() as u16).to_le_bytes()[..], &index, &data].concat()
        }))
        .run(|data| {
            let Some((size, data)) = data.split_first_chunk() else {
                return;
            };
            let size = usize::from(u16::from_le_bytes(*size));
            let (index, data) = data.split_at(size.min(data.len()));
            let Ok(dictionary) = Dictionary::new(data.to_vec(), index) else {
                return;
            };
            for word in ["", "a", "word", "word1234", "zebra", "\u{ff}"] {
                let _ = dictionary.contains(word.as_bytes());
            }
        });
}
