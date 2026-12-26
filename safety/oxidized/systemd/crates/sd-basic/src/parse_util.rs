use crate::errno::errno_from_name;
use crate::extract_word::{ExtractFlags, extract_first_word};
use crate::string_util::{WHITESPACE, in_set, skip_leading_chars, strv_case_in};
use crate::{Errno, Result};

pub fn parse_boolean(v: &str) -> Result<bool> {
    if strv_case_in(v, &["1", "yes", "y", "true", "t", "on"]) {
        Ok(true)
    } else if strv_case_in(v, &["0", "no", "n", "false", "f", "off"]) {
        Ok(false)
    } else {
        Err(Errno::EINVAL)
    }
}

/// `None` for the empty string and for `third`, the name of the automatic setting.
pub fn parse_tristate_full(v: &str, third: Option<&str>) -> Result<Option<bool>> {
    if v.is_empty() || Some(v) == third {
        Ok(None)
    } else {
        parse_boolean(v).map(Some)
    }
}

pub fn parse_tristate(v: &str) -> Result<Option<bool>> {
    parse_tristate_full(v, None)
}

pub fn parse_pid(s: &str) -> Result<libc::pid_t> {
    let pid = libc::pid_t::try_from(safe_atou64(s)?).map_err(|_e| Errno::ERANGE)?;
    if pid <= 0 {
        Err(Errno::ERANGE)
    } else {
        Ok(pid)
    }
}

pub fn parse_mode(s: &str) -> Result<libc::mode_t> {
    let m = safe_atou_full(s, 8 | SAFE_ATO_REFUSE_PLUS_MINUS)?;
    if m > 0o7777 {
        Err(Errno::ERANGE)
    } else {
        Ok(m)
    }
}

pub fn parse_ifindex(s: &str) -> Result<i32> {
    let ifi = safe_atoi(s)?;
    if ifi <= 0 {
        Err(Errno::EINVAL)
    } else {
        Ok(ifi)
    }
}

pub const IPV4_MIN_MTU: u32 = 68;
pub const IPV6_MIN_MTU: u32 = 1280;

pub fn parse_mtu(family: i32, s: &str) -> Result<u32> {
    let u = u32::try_from(parse_size(s, 1024)?).map_err(|_e| Errno::ERANGE)?;
    let min = match family {
        libc::AF_INET => IPV4_MIN_MTU,
        libc::AF_INET6 => IPV6_MIN_MTU,
        _ => 0,
    };
    if u < min { Err(Errno::ERANGE) } else { Ok(u) }
}

/// strtoull(): value, bytes consumed; `ERANGE` on overflow. Nothing consumed if no digits.
fn strtoull(s: &str, base: u32) -> Result<(u64, usize)> {
    let b = s.as_bytes();
    let mut i = b
        .iter()
        .take_while(|c| matches!(c, b' ' | 0x09..=0x0d))
        .count();
    let negative = b.get(i) == Some(&b'-');
    if matches!(b.get(i), Some(b'+' | b'-')) {
        i += 1;
    }
    let digit = |i: usize, base: u32| b.get(i).and_then(|c| (*c as char).to_digit(base));
    let zero = b.get(i) == Some(&b'0');
    let mut base = base;
    // Upstream is built as C17, whose strtoull() does not know the prefix 0b.
    if matches!(base, 0 | 16)
        && zero
        && matches!(b.get(i + 1), Some(b'x' | b'X'))
        && digit(i + 2, 16).is_some()
    {
        (base, i) = (16, i + 2);
    } else if base == 0 {
        base = if zero { 8 } else { 10 };
    }

    let start = i;
    let mut v = 0u64;
    let mut overflow = false;
    while let Some(d) = digit(i, base) {
        match v
            .checked_mul(base.into())
            .and_then(|v| v.checked_add(d.into()))
        {
            Some(n) => v = n,
            None => overflow = true,
        }
        i += 1;
    }
    if i == start {
        return Ok((0, 0));
    }
    if overflow {
        return Err(Errno::ERANGE);
    }
    Ok((if negative { v.wrapping_neg() } else { v }, i))
}

/// Size with the suffixes B, K, M, G, T, P, E, powers of `base` (1000 or 1024). Several terms of
/// decreasing unit add up.
pub fn parse_size(t: &str, base: u64) -> Result<u64> {
    let base = if base == 1000 { 1000u64 } else { 1024 };
    let table = [
        ("E", 6),
        ("P", 5),
        ("T", 4),
        ("G", 3),
        ("M", 2),
        ("K", 1),
        ("B", 0),
        ("", 0),
    ];
    let mut p = t;
    let mut r = 0u64;
    let mut start = 0;
    loop {
        p = skip_leading_chars(p, WHITESPACE);
        let (l, used) = strtoull(p, 10)?;
        if used == 0 {
            return Err(Errno::EINVAL);
        }
        if p.starts_with('-') {
            return Err(Errno::ERANGE);
        }
        let mut e = &p[used..];
        let mut frac = 0f64;
        if let Some(rest) = e.strip_prefix('.') {
            e = rest;
            if e.starts_with(|c: char| c.is_ascii_digit()) {
                let (l2, used) = strtoull(e, 10)?;
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "upstream rounds a fraction of more than 15 digits the same way"
                )]
                let digits = l2 as f64;
                frac = digits;
                for _ in 0..used {
                    frac /= 10.0;
                }
                e = &e[used..];
            }
        }
        e = skip_leading_chars(e, WHITESPACE);
        let i = (start..table.len())
            .find(|i| e.starts_with(table[*i].0))
            .ok_or(Errno::EINVAL)?;
        let factor = base.pow(table[i].1);
        // Upstream wraps for the highest number with a fraction, and thereby accepts it.
        if l.wrapping_add(u64::from(frac > 0.0)) > u64::MAX / factor {
            return Err(Errno::ERANGE);
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "all factors are exact, 1000^6 without its trailing zero bits has 42"
        )]
        let term = l
            .wrapping_mul(factor)
            .wrapping_add((frac * factor as f64) as u64);
        r = r.checked_add(term).ok_or(Errno::ERANGE)?;
        p = &e[table[i].0.len()..];
        start = i + 1;
        if p.is_empty() {
            return Ok(r);
        }
    }
}

/// `ERANGE` outside of 512..4096, `EINVAL` if not a power of two.
pub fn parse_sector_size(t: &str) -> Result<u64> {
    let ss = safe_atou64(t).map_err(|e| {
        crate::log_full_errno_field!(
            crate::log::LOG_ERR,
            e,
            "Failed to parse sector size parameter {t}"
        )
    })?;
    if !(512..=4096).contains(&ss) {
        log_error!("Sector size not between 512 and 4096: {t}");
        return Err(Errno::ERANGE);
    }
    if !ss.is_power_of_two() {
        log_error!("Sector size not power of 2: {t}");
        return Err(Errno::EINVAL);
    }
    Ok(ss)
}

/// `N` or `N-M`; the order of the bounds is not checked.
pub fn parse_range(t: &str) -> Result<(u32, u32)> {
    let mut p = Some(t);
    let word = extract_first_word(&mut p, Some("-"), ExtractFlags::DONT_COALESCE_SEPARATORS)?
        .ok_or(Errno::EINVAL)?;
    let l = safe_atou(&word)?;
    match p {
        None => Ok((l, l)),
        Some("") => Err(Errno::EINVAL),
        Some(p) => Ok((l, safe_atou(p)?)),
    }
}

/// A name or number, 0 included.
pub fn parse_errno(t: &str) -> Result<i32> {
    if let Some(e) = errno_from_name(t) {
        return Ok(e);
    }
    let e = safe_atoi(t)?;
    if (0..=4095).contains(&e) {
        Ok(e)
    } else {
        Err(Errno::ERANGE)
    }
}

pub fn parse_fd(t: &str) -> Result<i32> {
    let fd = safe_atoi(t)?;
    if fd < 0 { Err(Errno::EBADF) } else { Ok(fd) }
}

/// A shell path, or a boolean that says whether to copy the caller's shell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UserShell {
    Path(String),
    Copy(bool),
}

pub fn parse_user_shell(s: &str) -> Result<UserShell> {
    if s.starts_with('/') && crate::path_util::path_is_normalized(s) {
        return Ok(UserShell::Path(s.into()));
    }
    Ok(UserShell::Copy(parse_boolean(s)?))
}

/// Flags to be ORed into the base of the `_full` functions.
pub const SAFE_ATO_REFUSE_PLUS_MINUS: u32 = 1 << 30;
pub const SAFE_ATO_REFUSE_LEADING_ZERO: u32 = 1 << 29;
pub const SAFE_ATO_REFUSE_LEADING_WHITESPACE: u32 = 1 << 28;
const SAFE_ATO_ALL_FLAGS: u32 =
    SAFE_ATO_REFUSE_PLUS_MINUS | SAFE_ATO_REFUSE_LEADING_ZERO | SAFE_ATO_REFUSE_LEADING_WHITESPACE;

/// Python style prefixes instead of C's leading zero for octal; only if no base was given.
fn mangle_base(s: &str, base: u32) -> (&str, u32) {
    if base == 0 {
        if let Some(s) = s.strip_prefix("0b").or_else(|| s.strip_prefix("0B")) {
            return (s, 2);
        }
        if let Some(s) = s.strip_prefix("0o").or_else(|| s.strip_prefix("0O")) {
            return (s, 8);
        }
    }
    (s, base)
}

/// Signs and leading zeroes are fine unless refused by a flag. Negative input is `ERANGE`.
pub fn safe_atou64_full(s: &str, base: u32) -> Result<u64> {
    if base & SAFE_ATO_REFUSE_LEADING_WHITESPACE != 0
        && s.bytes().next().is_none_or(|c| in_set(WHITESPACE, c))
    {
        return Err(Errno::EINVAL);
    }
    let s = skip_leading_chars(s, WHITESPACE);
    if base & SAFE_ATO_REFUSE_PLUS_MINUS != 0 && s.starts_with(['+', '-']) {
        return Err(Errno::EINVAL);
    }
    if base & SAFE_ATO_REFUSE_LEADING_ZERO != 0 && s.starts_with('0') && s != "0" {
        return Err(Errno::EINVAL);
    }
    let (s, base) = mangle_base(s, base & !SAFE_ATO_ALL_FLAGS);
    let (l, used) = strtoull(s, base)?;
    if used == 0 || used != s.len() {
        return Err(Errno::EINVAL);
    }
    if l != 0 && s.starts_with('-') {
        return Err(Errno::ERANGE);
    }
    Ok(l)
}

pub fn safe_atou64(s: &str) -> Result<u64> {
    safe_atou64_full(s, 0)
}

pub fn safe_atoux64(s: &str) -> Result<u64> {
    safe_atou64_full(s, 16)
}

pub fn safe_atozu(s: &str) -> Result<usize> {
    safe_atou64(s).map(|v| v as usize)
}

pub fn safe_atou_full(s: &str, base: u32) -> Result<u32> {
    u32::try_from(safe_atou64_full(s, base)?).map_err(|_e| Errno::ERANGE)
}

pub fn safe_atou(s: &str) -> Result<u32> {
    safe_atou_full(s, 0)
}

pub fn safe_atou_bounded(s: &str, min: u32, max: u32) -> Result<u32> {
    let v = safe_atou(s)?;
    if (min..=max).contains(&v) {
        Ok(v)
    } else {
        Err(Errno::ERANGE)
    }
}

pub fn safe_atou16_full(s: &str, base: u32) -> Result<u16> {
    u16::try_from(safe_atou_full(s, base)?).map_err(|_e| Errno::ERANGE)
}

pub fn safe_atou16(s: &str) -> Result<u16> {
    safe_atou16_full(s, 0)
}

pub fn safe_atoux16(s: &str) -> Result<u16> {
    safe_atou16_full(s, 16)
}

pub fn safe_atou8_full(s: &str, base: u32) -> Result<u8> {
    u8::try_from(safe_atou_full(s, base)?).map_err(|_e| Errno::ERANGE)
}

pub fn safe_atou8(s: &str) -> Result<u8> {
    safe_atou8_full(s, 0)
}

pub fn safe_atoi64(s: &str) -> Result<i64> {
    let s = skip_leading_chars(s, WHITESPACE);
    let (s, base) = mangle_base(s, 0);
    // strtoull() wraps negative numbers, so take the sign off first.
    let unsigned = skip_leading_chars(s, " \t\n\r\x0b\x0c");
    let (negative, digits) = match unsigned.strip_prefix('-') {
        Some(d)
            if !d.starts_with(|c: char| {
                c.is_ascii_whitespace() || c == '\x0b' || matches!(c, '+' | '-')
            }) =>
        {
            (true, d)
        }
        Some(_) => return Err(Errno::EINVAL),
        None => (false, unsigned),
    };
    let (l, used) = strtoull(digits, base)?;
    if used == 0 {
        return Err(Errno::EINVAL);
    }
    // errno is looked at before trailing garbage, hence the order.
    let v = if negative {
        0i64.checked_sub_unsigned(l)
    } else {
        i64::try_from(l).ok()
    }
    .ok_or(Errno::ERANGE)?;
    if used != digits.len() {
        Err(Errno::EINVAL)
    } else {
        Ok(v)
    }
}

pub fn safe_atoi(s: &str) -> Result<i32> {
    i32::try_from(safe_atoi64(s)?).map_err(|_e| Errno::ERANGE)
}

pub fn safe_atoi16(s: &str) -> Result<i16> {
    i16::try_from(safe_atoi64(s)?).map_err(|_e| Errno::ERANGE)
}

pub fn safe_atod(s: &str) -> Result<f64> {
    let c = std::ffi::CString::new(s).map_err(|_e| Errno::EINVAL)?;
    // SAFETY: the name is terminated, and there is no other locale to take over.
    let loc =
        unsafe { libc::newlocale(libc::LC_NUMERIC_MASK, c"C".as_ptr(), std::ptr::null_mut()) };
    if loc.is_null() {
        return Err(Errno::last());
    }
    let mut end = std::ptr::null_mut();
    Errno::clear();
    // SAFETY: a terminated string and the locale from above, which is not freed yet.
    let d = unsafe { strtod_l(c.as_ptr(), &mut end, loc) };
    let errno = Errno::last_raw();
    // SAFETY: nobody else uses this locale.
    unsafe { libc::freelocale(loc) };
    if errno > 0 {
        return Err(Errno::from_raw(errno));
    }
    if s.is_empty() || !std::ptr::eq(end, c.as_ptr().wrapping_add(s.len())) {
        return Err(Errno::EINVAL);
    }
    Ok(d)
}

unsafe extern "C" {
    fn strtod_l(s: *const libc::c_char, end: *mut *mut libc::c_char, loc: libc::locale_t) -> f64;
}

/// Reads up to `digits` digits as if padded with zeroes, rounding by the next one; all digits are
/// consumed.
pub fn parse_fractional_part_u(p: &mut &str, digits: usize) -> Result<u32> {
    let s = p.as_bytes();
    let n = s.iter().take_while(|c| c.is_ascii_digit()).count();
    if n == 0 && digits > 0 {
        return Err(Errno::EINVAL);
    }
    let mut val = 0u32;
    let padded = s[..n].iter().copied().chain(std::iter::repeat(b'0'));
    for d in padded.take(digits) {
        val = val.wrapping_mul(10).wrapping_add((d - b'0').into());
    }
    if n > digits && s[digits] >= b'5' {
        val = val.wrapping_add(1);
    }
    *p = &p[n..];
    Ok(val)
}

pub fn nice_is_valid(n: i32) -> bool {
    (-20..20).contains(&n)
}

pub fn parse_nice(s: &str) -> Result<i32> {
    let n = safe_atoi(s)?;
    if nice_is_valid(n) {
        Ok(n)
    } else {
        Err(Errno::ERANGE)
    }
}

pub fn parse_ip_port(s: &str) -> Result<u16> {
    match safe_atou16_full(s, SAFE_ATO_REFUSE_LEADING_WHITESPACE)? {
        0 => Err(Errno::EINVAL),
        l => Ok(l),
    }
}

pub fn parse_ip_port_range(s: &str, allow_zero: bool) -> Result<(u16, u16)> {
    let (l, h) = parse_range(s)?;
    let (Ok(l), Ok(h)) = (u16::try_from(l), u16::try_from(h)) else {
        return Err(Errno::EINVAL);
    };
    if (!allow_zero && (l == 0 || h == 0)) || h < l {
        return Err(Errno::EINVAL);
    }
    Ok((l, h))
}

pub fn oom_score_adjust_is_valid(v: i32) -> bool {
    (-1000..=1000).contains(&v)
}

pub fn parse_oom_score_adjust(s: &str) -> Result<i32> {
    let v = safe_atoi(s)?;
    if oom_score_adjust_is_valid(v) {
        Ok(v)
    } else {
        Err(Errno::ERANGE)
    }
}

/// A load average with 11 fractional bits, the kernel's representation.
pub type LoadAvg = u64;

pub const LOADAVG_PRECISION_BITS: u32 = 11;

pub fn loadavg_int_side(x: LoadAvg) -> u64 {
    x >> LOADAVG_PRECISION_BITS
}

pub fn loadavg_decimal_side(x: LoadAvg) -> u64 {
    loadavg_int_side((x & ((1 << LOADAVG_PRECISION_BITS) - 1)) * 100)
}

/// `i` and `f` are the integer part and the two decimals.
pub fn store_loadavg_fixed_point(i: u64, f: u64) -> Result<LoadAvg> {
    if i > u64::MAX >> LOADAVG_PRECISION_BITS || f >= 100 {
        return Err(Errno::ERANGE);
    }
    Ok(i << LOADAVG_PRECISION_BITS | (f << LOADAVG_PRECISION_BITS).div_ceil(100))
}

pub fn parse_loadavg_fixed_point(s: &str) -> Result<LoadAvg> {
    let (i, f) = s.split_once('.').ok_or(Errno::EINVAL)?;
    store_loadavg_fixed_point(safe_atou64_full(i, 10)?, safe_atou64_full(f, 10)?)
}

pub const NFT_NAME_MAXLEN: usize = 256;

pub fn nft_identifier_valid(id: &str) -> bool {
    id.len() < NFT_NAME_MAXLEN
        && id.starts_with(|c: char| c.is_ascii_alphabetic())
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || in_set("/\\_.", c))
}

#[cfg(test)]
#[path = "tests/parse_util.rs"]
mod tests;
