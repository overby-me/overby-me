//! Damaged headers of both versions: whatever libcryptsetup refuses has to be refused, and whatever both take has to be the same to both, and
//! the same on the disk after it was repaired. Needs no virtual machine, only the library and `cryptsetup`. `$N` says how many,
//! and `$SEED` with which one to begin. Those that are different are left in the directory `$KEEP`.

use sd_crypt::hash::Hash;

use super::{LUKS_UUID, QUICK};
use crate::harness::{SIDES, run, sh};

const COPY: usize = 16384;
const BINARY: usize = 4096;
const BASES: u64 = 3;

/// xorshift64*
struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 32) as usize % n
    }

    fn one_of<T: Copy>(&mut self, of: &[T]) -> T {
        of[self.below(of.len())]
    }
}

const WORDS: &[&str] = &[
    "0",
    "1",
    "-1",
    "31",
    "32",
    "512",
    "4096",
    "4095",
    "16384",
    "32768",
    "258048",
    "16744448",
    "16777216",
    "18446744073709551615",
    "4294967296",
    "1e3",
    "0.5",
    "null",
    "true",
    "{}",
    "[]",
    "[\"0\"]",
    "\"\"",
    "\"0\"",
    "\"00\"",
    "\"dynamic\"",
    "\"crypt\"",
    "\"linear\"",
    "\"luks2\"",
    "\"reencrypt\"",
    "\"raw\"",
    "\"none\"",
    "\"sha1\"",
    "\"sha512\"",
    "\"argon2id\"",
    "\"pbkdf2\"",
    "\"aes-cbc-essiv:sha256\"",
    "\"keyslots\"",
    "\"segments\"",
    "\"digests\"",
    "\"tokens\"",
    "\"config\"",
    "\"priority\"",
    "\"requirements\"",
    "\"mandatory\"",
    "\"flags\"",
    "\"online-reencrypt\"",
    "\"allow-discards\"",
    "\"backup-final\"",
    "\"\\u00e4\"",
    "\"\\/\"",
    ",",
    ":",
    " ",
    "/**/",
];

/// Where the values and names of a text begin and end
fn tokens(json: &[u8]) -> Vec<(usize, usize)> {
    let mut all = Vec::new();
    let mut i = 0;
    while i < json.len() {
        let start = i;
        if json[i] == b'"' {
            i += 1;
            while i < json.len() && json[i] != b'"' {
                i += 1;
            }
            i += 1;
        } else if json[i].is_ascii_alphanumeric() {
            while i < json.len() && json[i].is_ascii_alphanumeric() {
                i += 1;
            }
        } else {
            i += 1;
        }
        all.push((start, i.min(json.len())));
    }
    all
}

fn change(json: &mut Vec<u8>, r: &mut Random) {
    let all = tokens(json);
    let (start, end) = r.one_of(&all);
    let (from, to) = r.one_of(&all);
    let piece = json[from..to].to_vec();
    match r.below(6) {
        0 => json[start] = r.one_of(b" 0123456789abcxyz{}[],:\"\\-."),
        1 => drop(json.splice(start..end, [])),
        2 => drop(json.splice(start..start, piece)),
        3 => drop(json.splice(start..end, piece)),
        _ => drop(json.splice(start..end, r.one_of(WORDS).bytes())),
    }
}

fn sum(copy: &mut [u8]) {
    copy[448..512].fill(0);
    let sum = Hash::Sha256.digest(&[copy]);
    copy[448..480].copy_from_slice(&sum);
}

/// What is wrong is the same for the same number.
fn damage(bases: &[Vec<u8>], seed: u64) -> Vec<u8> {
    let mut b = bases[(seed % BASES) as usize].clone();
    let mut r = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    if seed % BASES == 0 {
        for _ in 0..=r.below(2) {
            let at = r.below(592);
            b[at] = r.one_of(&[0, 1, 7, 0x7f, 0x80, 0xff, b[at] ^ 1, b[at].wrapping_add(1)]);
        }
        return b;
    }
    let which = r.one_of(&[&[0usize][..], &[1], &[0, 1]]);
    match r.below(10) {
        // The binary part
        0..=2 => {
            let (at, bit, fixed) = (r.below(512), r.below(8), r.below(3) != 0);
            // OpenSSL does not see this bit in the name of a hash.
            if (72..104).contains(&at) && bit == 5 {
                return b;
            }
            for c in which {
                let copy = &mut b[c * COPY..][..COPY];
                copy[at] ^= 1 << bit;
                if fixed {
                    sum(copy);
                }
            }
        }
        // The order of the copies, and one that is not there
        3 => {
            let sequence = r.below(9) as u8;
            for c in which {
                let copy = &mut b[c * COPY..][..COPY];
                copy[23] = sequence;
                sum(copy);
            }
        }
        4 => {
            for c in which {
                b[c * COPY..][..r.one_of(&[1, 8, 512, 4096, COPY])].fill(0);
            }
        }
        _ => {
            let area = &b[BINARY..COPY];
            let end = area.iter().position(|b| *b == 0).unwrap();
            let mut json = area[..end].to_vec();
            for _ in 0..=r.below(2) {
                change(&mut json, &mut r);
            }
            json.resize(COPY - BINARY, 0);
            for c in which {
                let copy = &mut b[c * COPY..][..COPY];
                copy[BINARY..].copy_from_slice(&json);
                sum(copy);
            }
        }
    }
    b
}

pub fn bases() -> Vec<Vec<u8>> {
    ["luks1", "luks2", "tokens"]
        .iter()
        .map(|name| std::fs::read(name).unwrap())
        .collect()
}

/// Writes one of them to `test`.
pub fn write(bases: &[Vec<u8>], seed: u64) {
    use std::os::unix::fs::FileExt;
    let file = std::fs::File::options().write(true).open("test").unwrap();
    file.write_all_at(&damage(bases, seed), 0).unwrap();
}

/// The headers without their salts, which are new in each, and thus without their checksums
pub fn now(seed: u64) -> String {
    use std::os::unix::fs::FileExt;
    let mut b = vec![0; 2 * COPY];
    let test = std::fs::File::open("test").unwrap();
    test.read_exact_at(&mut b, 0).unwrap();
    if let Ok(dir) = std::env::var("KEEP_NOW") {
        let side = std::env::var("SIDE").unwrap();
        std::fs::write(format!("{dir}/{seed}.{side}"), &b).unwrap();
    }
    if b.starts_with(b"LUKS\xba\xbe\0\x02") || b[COPY..].starts_with(b"SKUL\xba\xbe") {
        for copy in b.chunks_mut(COPY) {
            copy[104..168].fill(0);
            copy[448..512].fill(0);
        }
    }
    sd_basic::hexdecoct::hexmem(&Hash::Sha256.digest(&[&b])[..8])
}

/// Leaves the headers of one of them in `$KEEP`: before, and after each side has seen them.
fn keep(seed: u64) {
    let Ok(dir) = std::env::var("KEEP") else {
        return;
    };
    std::fs::write(format!("{dir}/{seed}"), damage(&bases(), seed)).unwrap();
    // SAFETY: no other thread of this program looks at its environment.
    unsafe { std::env::set_var("KEEP_NOW", &dir) };
    for side in SIDES {
        run(side, &format!("init test\ndamage {seed} 1"));
    }
    // SAFETY: as above.
    unsafe { std::env::remove_var("KEEP_NOW") };
}

fn number(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |n| n.parse().unwrap())
}

/// JSON that others can have written: what each side makes of it, and what it writes after a change to something else. The third is what we
/// write if that is not the same: see the head of src/json.rs.
const FOREIGN: &[(&str, &[u8], Option<&[u8]>)] = &[
    (
        "nothing special",
        br#""a":[1,-2,true,null,"x/y","\u00e4\u20ac"]"#,
        None,
    ),
    ("a name twice", br#""a":1,"b":2,"a":{"x":3,"x":4}"#, None),
    (
        "the largest numbers",
        br#""a":[18446744073709551615,-9223372036854775808,9223372036854775808]"#,
        None,
    ),
    (
        "larger numbers",
        br#""a":[18446744073709551616,-9223372036854775809]"#,
        Some(br#""a":[18446744073709551616,-9223372036854775809]"#),
    ),
    (
        "fractions",
        br#""a":[2.50,1e3,0.1,-0.0]"#,
        Some(br#""a":[2.50,1e+3,0.1,-0.0]"#),
    ),
    (
        "characters",
        "\"\u{e4}\":\"\u{20ac}\u{1f600}\u{fffd}\"".as_bytes(),
        None,
    ),
    (
        "control characters",
        br#""a":"\u0000\u0001\n\t\u001f\u007f\\\"""#,
        None,
    ),
    (
        "bytes that are not UTF-8",
        b"\"a\":\"\xe4\xff\xc3\xa4\xe2\x82\"",
        None,
    ),
    ("white space", b" \"a\" :\n[ 1 ,\t2 ]", None),
];

#[test]
#[ignore = "wants libcryptsetup"]
fn foreign_json() {
    let dir = Directory::new("foreign");
    let good = std::fs::read("luks2").unwrap();
    let end = BINARY + good[BINARY..].iter().position(|b| *b == 0).unwrap();
    let json = &good[BINARY..end];
    let empty = b"\"tokens\":{}";
    let at = json.windows(empty.len()).position(|w| w == empty).unwrap();
    let mut bad = 0;
    for (what, token, ours_only) in FOREIGN {
        let token = [
            &b"\"tokens\":{\"0\":{\"type\":\"x\",\"keyslots\":[],"[..],
            token,
            b"}}",
        ]
        .concat();
        let mut text = [&json[..at], &token, &json[at + empty.len()..]].concat();
        text.resize(COPY - BINARY, 0);
        let mut b = good.clone();
        for copy in b.chunks_mut(COPY) {
            copy[BINARY..].copy_from_slice(&text);
            sum(copy);
        }
        let [library, ours] = SIDES.map(|side| {
            std::fs::write("test", &b).unwrap();
            sh("truncate -s 20M test");
            let said = run(
                side,
                "init test\nload LUKS2\nkey 0 @pass\nset_flags 8\nflags",
            );
            let written = std::fs::read("test").unwrap()[BINARY..COPY].to_vec();
            let end = written.iter().position(|b| *b == 0).unwrap();
            (said, written[..end].to_vec())
        });
        let find = |b: &[u8]| {
            let from = b.windows(9).position(|w| w == b"\"tokens\":").unwrap_or(0);
            let to = b
                .windows(11)
                .position(|w| w == b"\"segments\":")
                .unwrap_or(b.len());
            String::from_utf8_lossy(&b[from..to]).into_owned()
        };
        let expected = ours_only.map_or(library.1.clone(), |o| {
            [
                &json[..at],
                b"\"tokens\":{\"0\":{\"type\":\"x\",\"keyslots\":[],",
                o,
                b"}}",
                &json[at + empty.len()..],
            ]
            .concat()
        });
        let same = library.0 == ours.0
            && find(&expected) == find(&ours.1)
            && library.0.contains("ok \"0x8\"");
        println!(
            "{} {what}: C {} R {}",
            if same { "same" } else { "---" },
            find(&library.1),
            find(&ours.1)
        );
        if !same {
            println!("C {}R {}", library.0, ours.0);
            bad += 1;
        }
    }
    drop(dir);
    assert_eq!(bad, 0);
}

/// A new one, with good headers in it
struct Directory(std::path::PathBuf);

impl Directory {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("sd-luks-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_current_dir(&dir).unwrap();
        sh(&format!(
            "printf pass > pass; truncate -s 20M luks1 luks2 tokens test; cryptsetup --batch-mode --type luks1 --pbkdf-force-iterations 1000 --uuid {LUKS_UUID} \
             luksFormat luks1 pass; for i in luks2 tokens; do cryptsetup {QUICK} --uuid {LUKS_UUID} luksFormat $i pass; done; \
             cryptsetup {QUICK} luksAddKey --key-file pass tokens pass; cryptsetup config --priority prefer --key-slot 1 tokens; \
             cryptsetup token add --key-description x --key-slot 1 tokens; \
             printf '%s' '{{\"type\":\"foo\",\"keyslots\":[\"0\"],\"a/b\":[1,2.50,null]}}' | cryptsetup token import tokens; \
             for i in luks1 luks2 tokens; do truncate -s 32K $i; done"
        ));
        Self(dir)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        std::env::set_current_dir("/").unwrap();
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
#[ignore = "wants libcryptsetup"]
fn random_damage() {
    let dir = Directory::new("damage");
    let (first, count) = (number("SEED", 1), number("N", 20000));
    let [library, ours] =
        SIDES.map(|side| run(side, &format!("init test\ndamage {first} {count}")));
    let bases = bases();
    let results = |s: &str| -> Vec<String> {
        let lines = s.lines().filter(|l| l.starts_with("seed "));
        lines.map(str::to_owned).collect()
    };
    let (library, ours) = (results(&library), results(&ours));
    assert_eq!(
        (library.len() as u64, ours.len() as u64),
        (count, count),
        "a side did not finish"
    );
    let refused = |l: &str| l.contains(" E");
    // json-c takes commas at the end, comments and more, and we do not. A copy like that is as good as none, and is written again if the
    // other one is good.
    let is_json = |i: usize| {
        let b = damage(&bases, first + i as u64);
        b[6..8] == [0, 1]
            || b.chunks(COPY).all(|c| {
                let end = c[BINARY..]
                    .iter()
                    .position(|b| *b == 0)
                    .unwrap_or(COPY - BINARY);
                serde_json::from_slice::<serde_json::Value>(&c[BINARY..][..end]).is_ok()
            })
    };
    let (mut same, mut taken, mut lenient, mut strict, mut bad) = (0, 0, 0, 0, 0);
    for (i, (l, o)) in library.iter().zip(&ours).enumerate() {
        if l == o {
            same += 1;
            taken += u32::from(!refused(l));
        } else if !is_json(i) {
            lenient += 1;
        } else if refused(o) && !refused(l) {
            strict += 1;
            if strict <= 20 {
                println!("STRICTER\nC {l}\nR {o}");
            }
        } else {
            bad += 1;
            if bad <= 20 {
                println!("---\nC {l}\nR {o}");
                keep(first + i as u64);
            }
        }
    }
    println!(
        "random_damage: {count} compared, {same} the same, {taken} of them opened by both, {strict} only by libcryptsetup, {lenient} differ since the JSON of a \
         copy is wrong, {bad} differ otherwise"
    );
    drop(dir);
    assert_eq!(bad, 0);
}
