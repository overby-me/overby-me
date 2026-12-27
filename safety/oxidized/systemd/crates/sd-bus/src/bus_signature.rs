//! Signature validation (bus-signature.c).

use crate::bus_type::*;
use sd_basic::{Errno, Result};

pub const SD_BUS_MAXIMUM_SIGNATURE_LENGTH: usize = 255;

fn signature_element_length_internal(
    s: &[u8],
    allow_dict_entry: bool,
    array_depth: u32,
    struct_depth: u32,
) -> Result<usize> {
    let at = |i: usize| s.get(i).copied().unwrap_or(0);

    let c = at(0);
    if bus_type_is_basic(c) || c == SD_BUS_TYPE_VARIANT {
        return Ok(1);
    }

    if c == SD_BUS_TYPE_ARRAY {
        if array_depth >= 32 {
            return Err(Errno::EINVAL);
        }
        let t = signature_element_length_internal(&s[1..], true, array_depth + 1, struct_depth)?;
        return Ok(t + 1);
    }

    if c == SD_BUS_TYPE_STRUCT_BEGIN {
        if struct_depth >= 32 {
            return Err(Errno::EINVAL);
        }

        let mut p = 1;
        while at(p) != SD_BUS_TYPE_STRUCT_END {
            p += signature_element_length_internal(&s[p..], false, array_depth, struct_depth + 1)?;
        }

        // The specification does not allow empty structures.
        if p < 2 {
            return Err(Errno::EINVAL);
        }
        return Ok(p + 1);
    }

    if c == SD_BUS_TYPE_DICT_ENTRY_BEGIN && allow_dict_entry {
        if struct_depth >= 32 {
            return Err(Errno::EINVAL);
        }

        let mut p = 1;
        let mut n = 0;
        while at(p) != SD_BUS_TYPE_DICT_ENTRY_END {
            if n == 0 && !bus_type_is_basic(at(p)) {
                return Err(Errno::EINVAL);
            }
            p += signature_element_length_internal(&s[p..], false, array_depth, struct_depth + 1)?;
            n += 1;
        }

        if n != 2 {
            return Err(Errno::EINVAL);
        }
        return Ok(p + 1);
    }

    Err(Errno::EINVAL)
}

/// The length of the first complete type of `s`.
pub fn signature_element_length(s: &str) -> Result<usize> {
    signature_element_length_internal(s.as_bytes(), true, 0, 0)
}

pub fn signature_is_single(s: &str, allow_dict_entry: bool) -> bool {
    signature_element_length_internal(s.as_bytes(), allow_dict_entry, 0, 0) == Ok(s.len())
}

pub fn signature_is_pair(s: &str) -> bool {
    s.bytes().next().is_some_and(bus_type_is_basic) && signature_is_single(&s[1..], false)
}

pub fn signature_is_valid(s: &str, allow_dict_entry: bool) -> bool {
    let mut p = 0;
    while p < s.len() {
        match signature_element_length_internal(&s.as_bytes()[p..], allow_dict_entry, 0, 0) {
            Ok(t) => p += t,
            Err(_) => return false,
        }
    }
    p <= SD_BUS_MAXIMUM_SIGNATURE_LENGTH
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus_internal::*;

    #[test]
    fn single() {
        assert!(signature_is_single("y", false));
        assert!(signature_is_single("u", false));
        assert!(signature_is_single("v", false));
        assert!(signature_is_single("as", false));
        assert!(signature_is_single("(ss)", false));
        assert!(!signature_is_single("()", false));
        assert!(!signature_is_single("(()()()()())", false));
        assert!(!signature_is_single("(((())))", false));
        assert!(signature_is_single("((((s))))", false));
        assert!(signature_is_single("{ss}", true));
        assert!(signature_is_single("a{ss}", false));
        assert!(!signature_is_single("uu", false));
        assert!(!signature_is_single("", false));
        assert!(!signature_is_single("(", false));
        assert!(!signature_is_single(")", false));
        assert!(!signature_is_single("())", false));
        assert!(!signature_is_single("((())", false));
        assert!(!signature_is_single("{)", false));
        assert!(!signature_is_single("{}", true));
        assert!(!signature_is_single("{sss}", true));
        assert!(!signature_is_single("{s}", true));
        assert!(!signature_is_single("{ss}", false));
        assert!(!signature_is_single("{ass}", true));
        assert!(!signature_is_single("a}", true));
    }

    #[test]
    fn pair() {
        assert!(signature_is_pair("yy"));
        assert!(signature_is_pair("ss"));
        assert!(signature_is_pair("sas"));
        assert!(signature_is_pair("sv"));
        assert!(signature_is_pair("sa(vs)"));
        assert!(!signature_is_pair(""));
        assert!(!signature_is_pair("va"));
        assert!(!signature_is_pair("sss"));
        assert!(!signature_is_pair("{s}ss"));
    }

    #[test]
    fn valid() {
        assert!(signature_is_valid("ssa{ss}sssub", true));
        assert!(signature_is_valid("ssa{ss}sssub", false));
        assert!(signature_is_valid("{ss}", true));
        assert!(!signature_is_valid("{ss}", false));
        assert!(signature_is_valid("", true));
        assert!(signature_is_valid("", false));
        assert!(signature_is_valid(
            "sssusa(uuubbba(uu)uuuu)a{u(uuuvas)}",
            false
        ));
        assert!(!signature_is_valid("a", false));
        assert!(signature_is_valid("as", false));
        assert!(signature_is_valid("aas", false));
        assert!(signature_is_valid("aaas", false));
        assert!(signature_is_valid(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaad",
            false
        ));
        assert!(signature_is_valid(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaas",
            false
        ));
        assert!(!signature_is_valid(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaau",
            false
        ));
        assert!(signature_is_valid(
            "((((((((((((((((((((((((((((((((s))))))))))))))))))))))))))))))))",
            false
        ));
        assert!(!signature_is_valid(
            "((((((((((((((((((((((((((((((((()))))))))))))))))))))))))))))))))",
            false
        ));
    }

    #[test]
    fn patterns() {
        assert!(namespace_complex_pattern("", ""));
        assert!(namespace_complex_pattern("foobar", "foobar"));
        assert!(namespace_complex_pattern("foobar.waldo", "foobar.waldo"));
        assert!(namespace_complex_pattern("foobar.", "foobar.waldo"));
        assert!(namespace_complex_pattern("foobar.waldo", "foobar."));
        assert!(!namespace_complex_pattern("foobar.waldo", "foobar"));
        assert!(!namespace_complex_pattern("foobar", "foobar.waldo"));
        assert!(!namespace_complex_pattern("", "foo"));
        assert!(!namespace_complex_pattern("foo", ""));
        assert!(!namespace_complex_pattern("foo.", ""));
        assert!(path_complex_pattern("", ""));
        assert!(!path_complex_pattern("", "/"));
        assert!(!path_complex_pattern("/", ""));
        assert!(path_complex_pattern("/", "/"));
        assert!(path_complex_pattern("/foobar/", "/"));
        assert!(!path_complex_pattern("/foobar/", "/foobar"));
        assert!(path_complex_pattern("/foobar", "/foobar"));
        assert!(!path_complex_pattern("/foobar", "/foobar/"));
        assert!(!path_complex_pattern("/foobar", "/foobar/waldo"));
        assert!(path_complex_pattern("/foobar/", "/foobar/waldo"));
        assert!(path_complex_pattern("/foobar/waldo", "/foobar/"));
        assert!(path_simple_pattern("/foo/", "/foo/bar/waldo"));
        assert!(namespace_simple_pattern("", ""));
        assert!(namespace_simple_pattern("", ".foobar"));
        assert!(namespace_simple_pattern("foobar", "foobar"));
        assert!(namespace_simple_pattern("foobar.waldo", "foobar.waldo"));
        assert!(namespace_simple_pattern("foobar", "foobar.waldo"));
        assert!(!namespace_simple_pattern("foobar.waldo", "foobar"));
        assert!(!namespace_simple_pattern("", "foo"));
        assert!(!namespace_simple_pattern("foo", ""));
        assert!(namespace_simple_pattern("foo.", "foo.bar.waldo"));
    }

    #[test]
    fn startswith() {
        assert_eq!(object_path_startswith("/foo/bar", "/foo"), Some("bar"));
        assert_eq!(object_path_startswith("/foo", "/foo"), Some(""));
        assert_eq!(object_path_startswith("/foo", "/"), Some("foo"));
        assert_eq!(object_path_startswith("/", "/"), Some(""));
        assert_eq!(object_path_startswith("/foo", "/bar"), None);
        assert_eq!(object_path_startswith("/", "/bar"), None);
        assert_eq!(object_path_startswith("/foo", ""), None);
    }

    #[test]
    fn object_path() {
        assert!(object_path_is_valid("/foo/bar"));
        assert!(object_path_is_valid("/foo"));
        assert!(object_path_is_valid("/"));
        assert!(object_path_is_valid("/foo5"));
        assert!(object_path_is_valid("/foo_5"));
        assert!(!object_path_is_valid(""));
        assert!(!object_path_is_valid("/foo/"));
        assert!(!object_path_is_valid("//"));
        assert!(!object_path_is_valid("//foo"));
        assert!(!object_path_is_valid("/foo//bar"));
        assert!(!object_path_is_valid("/foo/aaaäöä"));
    }

    #[test]
    fn prefixes() {
        assert_eq!(object_path_prefixes("/").count(), 0);
        assert_eq!(object_path_prefixes("/xxx").collect::<Vec<_>>(), ["/"]);
        assert_eq!(
            object_path_prefixes("/xxx/yyy/zzz").collect::<Vec<_>>(),
            ["/xxx/yyy", "/xxx", "/"]
        );
    }
}
