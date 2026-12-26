//! Enums that have a textual form, upstream's `DEFINE_STRING_TABLE_LOOKUP`.

/// Declares an enum whose variants are numbered from 0 and have a string each.
///
/// ```
/// sd_basic::string_table! {
///     /// What to do about it.
///     pub enum Action { Start = "start", Stop = "stop" }
/// }
/// assert_eq!(Action::Stop.as_str(), "stop");
/// assert_eq!(Action::from_string("start"), Some(Action::Start));
/// assert_eq!(Action::COUNT, 2);
/// ```
#[macro_export]
macro_rules! string_table {
    ($(#[$meta:meta])* $vis:vis enum $name:ident {
        $($(#[$vmeta:meta])* $variant:ident = $text:expr),+ $(,)?
    }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        #[repr(u8)]
        $vis enum $name { $($(#[$vmeta])* $variant),+ }

        #[allow(dead_code)]
        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant),+];
            pub const COUNT: usize = Self::ALL.len();

            pub const fn as_str(self) -> &'static str {
                match self { $($name::$variant => $text),+ }
            }

            pub fn from_string(s: &str) -> Option<Self> {
                Self::ALL.iter().copied().find(|v| v.as_str() == s)
            }

            /// `DEFINE_STRING_TABLE_LOOKUP_WITH_BOOLEAN()`: booleans are understood as well, false
            /// is the first variant.
            pub fn from_string_with_boolean(s: &str, yes: Self) -> Option<Self> {
                match $crate::parse_util::parse_boolean(s) {
                    Ok(true) => Some(yes),
                    Ok(false) => Some(Self::ALL[0]),
                    Err(_) => Self::from_string(s),
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.pad(self.as_str())
            }
        }
    };
}
