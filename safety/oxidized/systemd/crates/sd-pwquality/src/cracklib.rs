//! `FascistCheck()` of cracklib: whether somebody who knows words and names would guess a password.
//!
//! cracklib is under version 2.1 of the LGPL and no later one, so this is no translation. The rules and the messages were
//! found by asking its compiled library, version 2.10.4: which passwords it refuses if there is a single word in the
//! dictionary, or a single name. `tests/cracklib_answers.rs` has recorded answers for each rule. What to ask came from
//! its README ("it generates words from your username and gecos entry", "checks for simplistic patterns", "tries to
//! reverse-engineer your password into a dictionary word") and from what is known of the rules of the program Crack.
//! `tests/library.rs` compares random passwords with the library.
//!
//! The first 30 lines of its `fascist.c`, `packlib.c`, `rules.c` and `packer.h` were on the screen when its license was
//! looked up, that is notices, includes, macros and the first lines of one function, and nothing here comes from them.

use sd_basic::user_util::getpwuid_malloc;

use crate::dictionary::Dictionary;

/// Characters beyond that are not looked at.
const MAX_PASSWORD: usize = 255;
const MAX_GECOS: usize = 1023;

/// Ignored around a password.
const WHITESPACE: &[u8] = b"\t\n\x0b\x0c\r ";

/// What is left out of a password to find a word in it: characters of one of these kinds, but not of both. `<` and `>` are
/// in none.
const PUNCTUATION: &[u8] = b"!\"',.:;?`";
const SYMBOLS: &[u8] = b"#$%&()*+-/=@[\\]^_{|}~";

/// Characters that stand for letters.
const DISGUISES: [(u8, &[u8]); 7] = [
    (b'$', b"s"),
    (b'0', b"o"),
    (b'1', b"il"),
    (b'2', b"a"),
    (b'3', b"e"),
    (b'4', b"ah"),
    (b'5', b"s"),
];

pub struct User {
    pub name: Vec<u8>,
    pub gecos: Vec<u8>,
}

impl User {
    /// The one that runs this process.
    pub fn of_process() -> Option<Self> {
        let pw = getpwuid_malloc(nix::unistd::getuid().as_raw()).ok()?;
        Some(Self {
            name: pw.name.into(),
            gecos: pw.gecos.into(),
        })
    }
}

fn without(password: &[u8], characters: &[u8]) -> Vec<u8> {
    let mut rest = password.to_vec();
    rest.retain(|b| !characters.contains(b));
    rest
}

/// What the password may have been made of: the password itself, without up to two characters at one end or two of a
/// kind anywhere, and with letters for characters that look like them.
fn origins(password: &[u8]) -> Vec<Vec<u8>> {
    let n = password.len();
    let mut out = vec![
        password[1.min(n)..].to_vec(),
        password[2.min(n)..].to_vec(),
        password[..n.saturating_sub(1)].to_vec(),
        password[..n.saturating_sub(2)].to_vec(),
        without(password, PUNCTUATION),
        without(password, SYMBOLS),
    ];
    out.retain(|word| word.len() + 2 >= n);

    let mut undisguised = vec![password.to_vec()];
    for (disguise, letters) in DISGUISES {
        if !password.contains(&disguise) {
            continue;
        }
        for i in 0..undisguised.len() {
            for letter in letters {
                let mut word = undisguised[i].clone();
                for b in word.iter_mut().filter(|b| **b == disguise) {
                    *b = *letter;
                }
                undisguised.push(word);
            }
        }
    }
    out.append(&mut undisguised);
    out
}

fn reversed(word: &[u8]) -> Vec<u8> {
    word.iter().rev().copied().collect()
}

/// Finds names in a password.
struct Names<'a> {
    password: &'a [u8],
    /// Its origins, forwards and backwards.
    origins: Vec<Vec<u8>>,
}

impl<'a> Names<'a> {
    fn new(password: &'a [u8]) -> Self {
        let mut origins = origins(password);
        origins.extend_from_within(..);
        let half = origins.len() / 2;
        origins[half..].iter_mut().for_each(|word| word.reverse());
        Self { password, origins }
    }

    /// Whether the password is made of the name or of the start of it, or of the name twice.
    fn is_made_of(&self, name: &[u8]) -> bool {
        let is_start = |word: &[u8]| {
            word == name || word.len() == self.password.len() && name.starts_with(word)
        };
        if self.origins.iter().any(|word| is_start(word)) {
            return true;
        }
        if self.password.len() != 2 * name.len() {
            return false;
        }
        let (first, second) = self.password.split_at(name.len());
        [first, second]
            .iter()
            .all(|half| *half == name || half.iter().rev().eq(name))
    }
}

fn check_user(password: &[u8], user: &User) -> Option<&'static str> {
    let names = Names::new(password);
    if names.is_made_of(&user.name) {
        return Some("it is based on your username");
    }
    let gecos = user.gecos[..user.gecos.len().min(MAX_GECOS)].to_ascii_lowercase();
    let words: Vec<_> = gecos
        .split(|b| b.is_ascii_punctuation() || WHITESPACE.contains(b))
        .filter(|word| !word.is_empty())
        .collect();
    if words.iter().any(|word| names.is_made_of(word)) {
        return Some("it is based upon your password entry");
    }
    for (i, second) in words.iter().enumerate() {
        for first in &words[..i] {
            let made_of = |a: &[u8], b: &[u8]| names.is_made_of(&[a, b].concat());
            if made_of(first, second) || made_of(second, first) {
                return Some("it is derived from your password entry");
            }
            if made_of(&first[..1], second) {
                return Some("it is derivable from your password entry");
            }
            if made_of(&second[..1], first) {
                return Some("it's derivable from your password entry");
            }
        }
    }
    None
}

/// Two letters, six digits and a letter.
fn is_national_insurance_number(password: &[u8]) -> bool {
    password.len() == 9
        && password.iter().enumerate().all(|(i, b)| {
            if (2..8).contains(&i) {
                b.is_ascii_digit()
            } else {
                b.is_ascii_alphabetic()
            }
        })
}

/// What only depends on the password.
fn check_pattern(password: &[u8]) -> std::result::Result<Vec<u8>, &'static str> {
    if password.len() < 4 {
        return Err("it is WAY too short");
    }
    if password.len() < 6 {
        return Err("it is too short");
    }
    let mut different = password.to_vec();
    different.sort_unstable();
    different.dedup();
    if different.len() < 5 {
        return Err("it does not contain enough DIFFERENT characters");
    }

    let is_word = |b: &u8| !WHITESPACE.contains(b);
    let Some((start, end)) = password
        .iter()
        .position(is_word)
        .zip(password.iter().rposition(is_word))
    else {
        return Err("it is all whitespace");
    };
    let password = password[start..=end].to_ascii_lowercase();
    let neighbours = |pair: &&[u8]| pair[0].cast_signed().abs_diff(pair[1].cast_signed()) == 1;
    let steps = password.windows(2).filter(neighbours).count();
    if password.len() <= steps + 5 {
        return Err("it is too simplistic/systematic");
    }
    if is_national_insurance_number(&password) {
        return Err("it looks like a National Insurance number.");
    }
    Ok(password)
}

/// The checks, one after the other. `is_word` looks into the dictionary.
fn check(
    password: &[u8],
    user: Option<&User>,
    is_word: impl Fn(&[u8]) -> bool,
) -> Option<&'static str> {
    let password = match check_pattern(&password[..password.len().min(MAX_PASSWORD)]) {
        Ok(password) => password,
        Err(message) => return Some(message),
    };
    let Some(user) = user else {
        return Some("you are not registered in the password file");
    };
    let has_word = |password: &[u8]| origins(password).iter().any(|word| is_word(word));
    check_user(&password, user).or_else(|| {
        if has_word(&password) {
            Some("it is based on a dictionary word")
        } else if has_word(&reversed(&password)) {
            Some("it is based on a (reversed) dictionary word")
        } else {
            None
        }
    })
}

/// `FascistCheckUser()`: why somebody would guess the password, or `None` if it is fine. `dict_path` is the path of the
/// dictionary without the ending of its files.
pub fn fascist_check(
    password: &[u8],
    dict_path: &[u8],
    user: Option<&User>,
) -> Option<&'static str> {
    // Even before a password that is too short.
    let Ok(dictionary) = Dictionary::open(dict_path) else {
        return Some("error loading dictionary");
    };
    check(password, user, |word| dictionary.contains(word))
}

#[cfg(test)]
#[path = "tests/cracklib.rs"]
pub mod tests;
