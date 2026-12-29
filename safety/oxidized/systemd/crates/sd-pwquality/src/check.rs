//! `src/check.c` of libpwquality. All of it works on bytes.

use sd_basic::memory_util::Erased;
use sd_basic::user_util::getpwnam_malloc;

use crate::cracklib::{User, fascist_check};
use crate::error::{Error, Result};
use crate::settings::{NUM_CLASSES, Settings};

/// Shorter words are in a password by chance.
const MIN_WORD_LENGTH: usize = 4;

/// Whether changes are needed to get from one to the other, and how many. A character that is there several times in
/// a row counts once.
fn distance(old: &[u8], new: &[u8]) -> usize {
    let mut above: Vec<usize> = (0..=new.len()).collect();
    for (i, a) in (1..).zip(old) {
        let mut row = Vec::with_capacity(above.len());
        row.push(i);
        for (j, b) in new.iter().enumerate() {
            let least = above[j].min(above[j + 1]).min(row[j]);
            row.push(least + usize::from(a != b));
        }
        above = row;
    }
    above[new.len()]
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Digit,
    Upper,
    Lower,
    Other,
}

const CLASSES: [Class; NUM_CLASSES as usize] =
    [Class::Digit, Class::Upper, Class::Lower, Class::Other];

fn class(b: u8) -> Class {
    match b {
        b'0'..=b'9' => Class::Digit,
        b'A'..=b'Z' => Class::Upper,
        b'a'..=b'z' => Class::Lower,
        _ => Class::Other,
    }
}

fn count(password: &[u8], of: Class) -> i32 {
    password.iter().filter(|b| class(**b) == of).count() as i32
}

fn number_of_classes(password: &[u8]) -> i32 {
    CLASSES.iter().filter(|c| count(password, **c) > 0).count() as i32
}

/// The most characters in a row for which `same` says yes of each and the one before.
fn longest_run(password: &[u8], same: impl Fn(u8, u8) -> bool) -> i32 {
    let (mut longest, mut run) = (1, 1);
    for pair in password.windows(2) {
        run = if same(pair[0], pair[1]) { run + 1 } else { 1 };
        longest = longest.max(run);
    }
    longest
}

fn is_palindrome(password: &[u8]) -> bool {
    password.iter().eq(password.iter().rev())
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || haystack.windows(needle.len()).any(|w| w == needle)
}

/// Whether the word is in the password, forwards or backwards.
fn has_word(password: &[u8], word: &[u8]) -> bool {
    let found = |word: &[u8]| contains(password, word) || distance(password, word) == 0;
    let reversed: Vec<_> = word.iter().rev().copied().collect();
    word.len() >= MIN_WORD_LENGTH && (found(word) || found(&reversed))
}

fn has_word_of(password: &[u8], list: &[u8]) -> bool {
    list.split(|b| *b == b' ')
        .any(|word| has_word(password, &word.to_ascii_lowercase()))
}

/// The error if there are fewer characters than this of a class.
type Shortage = fn(i32) -> Error;

impl Settings {
    /// `simple()`: enough characters of each class, and enough of all together.
    fn check_length(&self, password: &[u8]) -> Result {
        let run = longest_run(password, |a, b| class(a) == class(b));
        if self.max_class_repeat > 1 && run > self.max_class_repeat {
            return Err(Error::MaxClassRepeat(self.max_class_repeat));
        }
        let mut size = self.min_length;
        let credits: [(Class, i32, Shortage); 4] = [
            (Class::Digit, self.dig_credit, Error::MinDigits),
            (Class::Upper, self.up_credit, Error::MinUppers),
            (Class::Lower, self.low_credit, Error::MinLowers),
            (Class::Other, self.oth_credit, Error::MinOthers),
        ];
        for (class, credit, error) in credits {
            let count = count(password, class);
            if credit >= 0 {
                size = size.saturating_sub(count.min(credit));
            } else if count < -credit {
                return Err(error(-credit));
            }
        }
        if password.len() < size.max(0) as usize {
            return Err(Error::MinLength(size));
        }
        Ok(())
    }

    fn has_user_name(&self, password: &[u8], user: &[u8]) -> Result<bool> {
        // As if calloc() was asked for a negative size.
        if self.user_substr < -1 {
            return Err(Error::MemAlloc);
        }
        let len = self.user_substr.max(0) as usize;
        Ok(if len >= MIN_WORD_LENGTH && user.len() > len {
            user.windows(len).any(|part| has_word(password, part))
        } else {
            has_word(password, user)
        })
    }

    /// `password_check()`
    fn check_rules(&self, password: &[u8], old: Option<&[u8]>, user: Option<&str>) -> Result {
        let lower = Erased::from(password.to_ascii_lowercase());
        let old = old.map(|old| Erased::from(old.to_ascii_lowercase()));
        if let Some(old) = &old {
            if *old == lower {
                return Err(Error::CaseChangesOnly);
            }
            if (distance(old, &lower) as i64) < i64::from(self.diff_ok)
                && password.len() < old.len() * 2
            {
                return Err(Error::TooSimilar);
            }
        }
        self.check_length(password)?;
        if old.is_some_and(|old| contains(&Erased::from([&*old, &*old].concat()), &lower)) {
            return Err(Error::Rotated);
        }
        if number_of_classes(password) < self.min_class {
            return Err(Error::MinClasses(self.min_class));
        }
        if is_palindrome(&lower) {
            return Err(Error::Palindrome);
        }
        if self.max_repeat != 0 && longest_run(password, |a, b| a == b) > self.max_repeat.max(1) {
            return Err(Error::MaxConsecutive(self.max_repeat));
        }
        let up = longest_run(password, |a, b| {
            b.cast_signed().checked_sub(1) == Some(a.cast_signed())
        });
        let down = longest_run(password, |a, b| {
            a.cast_signed().checked_sub(1) == Some(b.cast_signed())
        });
        if self.max_sequence != 0 && up.max(down) > self.max_sequence.max(1) {
            return Err(Error::MaxSequence(self.max_sequence));
        }
        if let Some(user) = user {
            if self.user_check
                && self.has_user_name(&lower, &user.to_ascii_lowercase().into_bytes())?
            {
                return Err(Error::UserCheck);
            }
            if self.gecos_check
                && let Ok(pw) = getpwnam_malloc(user)
                && has_word_of(&lower, pw.gecos.as_bytes())
            {
                return Err(Error::GecosCheck);
            }
        }
        if has_word_of(&lower, &self.bad_words) {
            return Err(Error::BadWords);
        }
        Ok(())
    }

    /// `pwquality_check()`: the score from 0 to 100, or what is wrong with it.
    pub fn check(&self, password: &[u8], old: Option<&[u8]>, user: Option<&str>) -> Result<i32> {
        if password.is_empty() {
            return Err(Error::EmptyPassword);
        }
        let user = user.filter(|user| !user.is_empty());
        let old = old.filter(|old| !old.is_empty());
        if old == Some(password) {
            return Err(Error::SamePassword);
        }
        let old = old.filter(|_| self.diff_ok != 0);
        self.check_rules(password, old, user)?;
        if self.dict_check {
            let me = User::of_process();
            if let Some(message) = fascist_check(password, self.dict_path(), me.as_ref()) {
                return Err(Error::CracklibCheck(message));
            }
        }
        Ok(self.score(password))
    }

    /// `password_score()`: the number of different characters, of differences between them, and of differences between
    /// these all count.
    fn score(&self, password: &[u8]) -> i32 {
        let mut buffer = Erased::from(password.to_vec());
        let mut score = (password.len() as i32)
            .saturating_sub(self.min_length)
            .saturating_mul(2);
        for step in 0..password.len().min(3) {
            let len = password.len() - step;
            // The counters are bytes, and one that has gone round is as good as none.
            let mut counters = [0u8; 256];
            for i in 0..len {
                let b = &mut counters[usize::from(buffer[i])];
                *b = b.wrapping_add(1);
                if i < len - 1 {
                    buffer[i] = buffer[i].abs_diff(buffer[i + 1]);
                }
            }
            score = score.saturating_add(counters.iter().filter(|n| **n > 0).count() as i32);
        }
        score += number_of_classes(password) * 2;
        let highest = self
            .min_length
            .saturating_mul(3)
            .saturating_add(NUM_CLASSES * 2);
        (score.saturating_mul(100) / highest - 50).clamp(0, 100)
    }
}

#[cfg(test)]
#[path = "tests/check.rs"]
mod tests;
