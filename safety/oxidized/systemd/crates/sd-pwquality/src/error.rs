//! `src/error.c` of libpwquality

use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The name of the setting.
    Integer(String),
    CfgfileOpen,
    CfgfileMalformed,
    /// Its name.
    UnknownSetting(String),
    MemAlloc,
    TooSimilar,
    MinDigits(i32),
    MinUppers(i32),
    MinLowers(i32),
    MinOthers(i32),
    MinLength(i32),
    Palindrome,
    CaseChangesOnly,
    Rotated,
    MinClasses(i32),
    MaxConsecutive(i32),
    EmptyPassword,
    SamePassword,
    /// What cracklib says.
    CracklibCheck(&'static str),
    Rng,
    GenerationFailed,
    UserCheck,
    GecosCheck,
    MaxClassRepeat(i32),
    BadWords,
    MaxSequence(i32),
}

pub type Result<T = ()> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::Integer(name) => return write!(f, "Bad integer value of setting - {name}"),
            Self::CfgfileOpen => "Opening the configuration file failed",
            Self::CfgfileMalformed => "The configuration file is malformed",
            Self::UnknownSetting(name) => return write!(f, "Unknown setting - {name}"),
            Self::MemAlloc => "Memory allocation error",
            Self::TooSimilar => "The password is too similar to the old one",
            Self::MinDigits(n) => {
                return write!(f, "The password contains less than {n} digits");
            }
            Self::MinUppers(n) => {
                return write!(f, "The password contains less than {n} uppercase letters");
            }
            Self::MinLowers(n) => {
                return write!(f, "The password contains less than {n} lowercase letters");
            }
            Self::MinOthers(n) => {
                return write!(
                    f,
                    "The password contains less than {n} non-alphanumeric characters"
                );
            }
            Self::MinLength(n) => {
                return write!(f, "The password is shorter than {n} characters");
            }
            Self::Palindrome => "The password is a palindrome",
            Self::CaseChangesOnly => "The password differs with case changes only",
            Self::Rotated => "The password is just rotated old one",
            Self::MinClasses(n) => {
                return write!(f, "The password contains less than {n} character classes");
            }
            Self::MaxConsecutive(n) => {
                return write!(
                    f,
                    "The password contains more than {n} same characters consecutively"
                );
            }
            Self::EmptyPassword => "No password supplied",
            Self::SamePassword => "The password is the same as the old one",
            Self::CracklibCheck(message) => {
                return write!(f, "The password fails the dictionary check - {message}");
            }
            Self::Rng => "Cannot obtain random numbers from the RNG device",
            Self::GenerationFailed => {
                "Password generation failed - required entropy too low for settings"
            }
            Self::UserCheck => "The password contains the user name in some form",
            Self::GecosCheck => {
                "The password contains words from the real name of the user in some form"
            }
            Self::MaxClassRepeat(n) => {
                return write!(
                    f,
                    "The password contains more than {n} characters of the same class consecutively"
                );
            }
            Self::BadWords => "The password contains forbidden words in some form",
            Self::MaxSequence(n) => {
                return write!(
                    f,
                    "The password contains monotonic sequence longer than {n} characters"
                );
            }
        };
        f.write_str(text)
    }
}
