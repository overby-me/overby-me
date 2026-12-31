use crate::value::Value;

pub fn sprintf_impl(vals: &[Value]) -> String {
    sprintf_impl_with_convfmt(vals, "%.6g")
}

pub fn sprintf_impl_with_convfmt(vals: &[Value], convfmt: &str) -> String {
    if vals.is_empty() {
        return String::new();
    }
    let fmt = vals[0].to_string_val();
    let mut result = String::new();
    let chars: Vec<char> = fmt.chars().collect();
    let mut i = 0;
    let mut arg_idx = 1;

    while i < chars.len() {
        if chars[i] == '%' {
            i += 1;
            if i >= chars.len() {
                result.push('%');
                break;
            }
            if chars[i] == '%' {
                result.push('%');
                i += 1;
                continue;
            }

            // Check for positional arg: n$ (e.g., %3$d)
            let mut positional_arg: Option<usize> = None;
            {
                let saved_i = i;
                let mut num = String::new();
                while i < chars.len() && chars[i].is_ascii_digit() {
                    num.push(chars[i]);
                    i += 1;
                }
                if i < chars.len() && chars[i] == '$' && !num.is_empty() {
                    positional_arg = num.parse::<usize>().ok();
                    i += 1; // skip $
                } else {
                    i = saved_i; // not positional, backtrack
                }
            }

            // Parse format spec
            let mut flags = String::new();
            while i < chars.len() && "-+ #0".contains(chars[i]) {
                flags.push(chars[i]);
                i += 1;
            }

            let mut width = String::new();
            if i < chars.len() && chars[i] == '*' {
                i += 1;
                // Check for *n$ (positional width)
                let mut wnum = String::new();
                let saved_i = i;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    wnum.push(chars[i]);
                    i += 1;
                }
                if i < chars.len() && chars[i] == '$' && !wnum.is_empty() {
                    let widx = wnum.parse::<usize>().unwrap_or(0);
                    if widx > 0 && widx < vals.len() {
                        width = format!("{}", vals[widx].to_num() as i64);
                    }
                    i += 1;
                } else {
                    i = saved_i;
                    if arg_idx < vals.len() {
                        width = format!("{}", vals[arg_idx].to_num() as i64);
                        arg_idx += 1;
                    }
                }
            } else {
                while i < chars.len() && chars[i].is_ascii_digit() {
                    width.push(chars[i]);
                    i += 1;
                }
            }

            let mut precision = String::new();
            let has_precision = if i < chars.len() && chars[i] == '.' {
                i += 1;
                if i < chars.len() && chars[i] == '*' {
                    i += 1;
                    // Check for .*n$ (positional precision)
                    let mut pnum = String::new();
                    let saved_i = i;
                    while i < chars.len() && chars[i].is_ascii_digit() {
                        pnum.push(chars[i]);
                        i += 1;
                    }
                    if i < chars.len() && chars[i] == '$' && !pnum.is_empty() {
                        let pidx = pnum.parse::<usize>().unwrap_or(0);
                        if pidx > 0 && pidx < vals.len() {
                            precision = format!("{}", vals[pidx].to_num() as i64);
                        }
                        i += 1;
                    } else {
                        i = saved_i;
                        if arg_idx < vals.len() {
                            precision = format!("{}", vals[arg_idx].to_num() as i64);
                            arg_idx += 1;
                        }
                    }
                } else {
                    while i < chars.len() && chars[i].is_ascii_digit() {
                        precision.push(chars[i]);
                        i += 1;
                    }
                }
                true
            } else {
                false
            };

            if i >= chars.len() {
                break;
            }

            let conv = chars[i];
            i += 1;

            // Check if conversion is valid before consuming an arg
            let is_valid_conv = matches!(
                conv,
                'd' | 'i'
                    | 'o'
                    | 'x'
                    | 'X'
                    | 'u'
                    | 'c'
                    | 's'
                    | 'f'
                    | 'F'
                    | 'e'
                    | 'E'
                    | 'g'
                    | 'G'
                    | 'a'
                    | 'A'
            );

            let val = if !is_valid_conv {
                // Unknown conversion: output literal %, don't consume arg
                result.push('%');
                if !flags.is_empty() {
                    result.push_str(&flags);
                }
                if !width.is_empty() {
                    result.push_str(&width);
                }
                if has_precision {
                    result.push('.');
                    result.push_str(&precision);
                }
                result.push(conv);
                continue;
            } else if let Some(pos) = positional_arg {
                if pos > 0 && pos < vals.len() {
                    &vals[pos]
                } else {
                    &Value::Uninitialized
                }
            } else if arg_idx < vals.len() {
                let v = &vals[arg_idx];
                arg_idx += 1;
                v
            } else {
                arg_idx += 1;
                &Value::Uninitialized
            };

            let width_val: i64 = width.parse().unwrap_or(0);
            let width_num: usize = width_val.unsigned_abs() as usize;
            let prec_num: usize = if has_precision {
                precision.parse().unwrap_or(0)
            } else {
                6 // default precision when no . is present
            };
            // Negative width from * means left-align
            let left_align = flags.contains('-') || width_val < 0;
            // Zero flag is ignored when precision is given for integer conversions
            let zero_pad = flags.contains('0')
                && !left_align
                && !(has_precision && matches!(conv, 'd' | 'i' | 'o' | 'x' | 'X' | 'u'));
            let plus_sign = flags.contains('+');
            let space_sign = flags.contains(' ');
            let alt_form = flags.contains('#');

            let formatted = match conv {
                'd' | 'i' => {
                    let n = val.to_num() as i64;
                    // Handle precision: %.0d with 0 produces empty string (or just sign)
                    if has_precision && prec_num == 0 && n == 0 {
                        if plus_sign {
                            "+".to_string()
                        } else if space_sign {
                            " ".to_string()
                        } else {
                            String::new()
                        }
                    } else {
                        let abs_str = if has_precision {
                            let s = format!("{}", n.unsigned_abs());
                            if s.len() < prec_num {
                                format!("{:0>width$}", s, width = prec_num)
                            } else {
                                s
                            }
                        } else {
                            format!("{}", n.unsigned_abs())
                        };
                        if n < 0 {
                            format!("-{abs_str}")
                        } else if plus_sign {
                            format!("+{abs_str}")
                        } else if space_sign {
                            format!(" {abs_str}")
                        } else {
                            abs_str
                        }
                    }
                }
                'o' => {
                    let n = val.to_num() as u64;
                    if has_precision && prec_num == 0 && n == 0 {
                        // %.0o with 0: empty, but # flag gives "0"
                        if alt_form {
                            "0".to_string()
                        } else {
                            String::new()
                        }
                    } else {
                        let s = format!("{n:o}");
                        let s = if has_precision && s.len() < prec_num {
                            format!("{s:0>width$}", width = prec_num)
                        } else {
                            s
                        };
                        if alt_form && !s.starts_with('0') {
                            format!("0{s}")
                        } else {
                            s
                        }
                    }
                }
                'x' => {
                    let n = val.to_num() as u64;
                    if has_precision && prec_num == 0 && n == 0 {
                        String::new()
                    } else {
                        let s = format!("{n:x}");
                        let s = if has_precision && s.len() < prec_num {
                            format!("{s:0>width$}", width = prec_num)
                        } else {
                            s
                        };
                        if alt_form && n != 0 {
                            format!("0x{s}")
                        } else {
                            s
                        }
                    }
                }
                'X' => {
                    let n = val.to_num() as u64;
                    if has_precision && prec_num == 0 && n == 0 {
                        String::new()
                    } else {
                        let s = format!("{n:X}");
                        let s = if has_precision && s.len() < prec_num {
                            format!("{s:0>width$}", width = prec_num)
                        } else {
                            s
                        };
                        if alt_form && n != 0 {
                            format!("0X{s}")
                        } else {
                            s
                        }
                    }
                }
                'u' => {
                    let n = val.to_num() as u64;
                    if has_precision && prec_num == 0 && n == 0 {
                        String::new()
                    } else {
                        let s = format!("{n}");
                        if has_precision && s.len() < prec_num {
                            format!("{s:0>width$}", width = prec_num)
                        } else {
                            s
                        }
                    }
                }
                'c' => {
                    // If the value is a string, use first character
                    match val {
                        Value::Str(s) => s.chars().take(1).collect(),
                        Value::StrNum(s) if s.trim().parse::<f64>().is_err() => {
                            s.chars().take(1).collect()
                        }
                        _ => {
                            let n = val.to_num() as u32;
                            if n == 0 {
                                "\0".to_string()
                            } else if !crate::text::is_utf8_locale() {
                                crate::text::raw_char(n as u8).to_string()
                            } else if let Some(c) = char::from_u32(n) {
                                c.to_string()
                            } else {
                                "\0".to_string()
                            }
                        }
                    }
                }
                's' => {
                    // For numeric values, use CONVFMT for conversion
                    let s = val.to_string_with_fmt(convfmt);
                    if has_precision {
                        let chars: Vec<char> = s.chars().collect();
                        chars[..chars.len().min(prec_num)].iter().collect()
                    } else {
                        s
                    }
                }
                'f' | 'F' => {
                    let n = val.to_num();
                    if n.is_nan() {
                        let s = if conv == 'F' { "NAN" } else { "nan" };
                        if n.is_sign_negative() {
                            format!("-{s}")
                        } else {
                            s.to_string()
                        }
                    } else if n.is_infinite() {
                        let s = if conv == 'F' { "INF" } else { "inf" };
                        if n < 0.0 {
                            format!("-{s}")
                        } else {
                            s.to_string()
                        }
                    } else {
                        let p = if has_precision { prec_num } else { 6 };
                        let mut s = format!("{n:.prec$}", prec = p);
                        // # flag: always show decimal point
                        if alt_form && p == 0 && !s.contains('.') {
                            s.push('.');
                        }
                        if plus_sign && n >= 0.0 {
                            format!("+{s}")
                        } else if space_sign && n >= 0.0 {
                            format!(" {s}")
                        } else {
                            s
                        }
                    }
                }
                'e' => {
                    let n = val.to_num();
                    let p = if has_precision { prec_num } else { 6 };
                    let s = format_scientific(n, p, false);
                    if plus_sign && n >= 0.0 {
                        format!("+{s}")
                    } else if space_sign && n >= 0.0 {
                        format!(" {s}")
                    } else {
                        s
                    }
                }
                'E' => {
                    let n = val.to_num();
                    let p = if has_precision { prec_num } else { 6 };
                    let s = format_scientific(n, p, true);
                    if plus_sign && n >= 0.0 {
                        format!("+{s}")
                    } else if space_sign && n >= 0.0 {
                        format!(" {s}")
                    } else {
                        s
                    }
                }
                'g' | 'G' => {
                    let n = val.to_num();
                    let p = if has_precision { prec_num.max(1) } else { 6 };
                    let s = if alt_form {
                        // # flag: don't strip trailing zeros
                        format_g_alt(n, p, conv == 'G')
                    } else {
                        format_g(n, p, conv == 'G')
                    };
                    if plus_sign && n >= 0.0 {
                        format!("+{s}")
                    } else if space_sign && n >= 0.0 {
                        format!(" {s}")
                    } else {
                        s
                    }
                }
                'a' | 'A' => {
                    let n = val.to_num();
                    if n.is_nan() {
                        let s = if conv == 'A' { "NAN" } else { "nan" };
                        if n.is_sign_negative() {
                            format!("-{s}")
                        } else {
                            s.to_string()
                        }
                    } else if n.is_infinite() {
                        let s = if conv == 'A' { "INF" } else { "inf" };
                        if n < 0.0 {
                            format!("-{s}")
                        } else {
                            s.to_string()
                        }
                    } else {
                        // Basic hex float (not fully compliant)
                        format!("%{conv}")
                    }
                }
                _ => format!("%{conv}"),
            };

            // Apply width padding. For %s, count characters rather than
            // bytes so non-ASCII input (e.g. a U+FFFD from lossy-decoded
            // source) pads to the same visual width as gawk's byte count
            // on the original bytes.
            let formatted_width = if conv == 's' || conv == 'c' {
                formatted.chars().count()
            } else {
                formatted.len()
            };
            if width_num > 0 && formatted_width < width_num {
                let pad = width_num - formatted_width;
                if left_align {
                    result.push_str(&formatted);
                    for _ in 0..pad {
                        result.push(' ');
                    }
                } else if zero_pad
                    && matches!(
                        conv,
                        'd' | 'i' | 'o' | 'x' | 'X' | 'u' | 'f' | 'e' | 'E' | 'g' | 'G'
                    )
                {
                    // Put sign/prefix before zeros
                    if formatted.starts_with("0x") || formatted.starts_with("0X") {
                        result.push_str(&formatted[..2]);
                        for _ in 0..pad {
                            result.push('0');
                        }
                        result.push_str(&formatted[2..]);
                    } else if formatted.starts_with('-')
                        || formatted.starts_with('+')
                        || formatted.starts_with(' ')
                    {
                        result.push(formatted.chars().next().unwrap());
                        for _ in 0..pad {
                            result.push('0');
                        }
                        result.push_str(&formatted[1..]);
                    } else {
                        for _ in 0..pad {
                            result.push('0');
                        }
                        result.push_str(&formatted);
                    }
                } else {
                    for _ in 0..pad {
                        result.push(' ');
                    }
                    result.push_str(&formatted);
                }
            } else {
                result.push_str(&formatted);
            }
        } else {
            // No backslash escape processing in format strings at runtime
            // (escapes are already processed by the lexer for string literals)
            result.push(chars[i]);
            i += 1;
        }
    }
    result
}

/// Replacement for sub/gsub: only & and \\ and \& are special
pub fn awk_replace(replacement: &str, matched: &str) -> String {
    // Gawk-compatible replacement processing for sub/gsub:
    // Only \ before & is special (\& → literal &)
    // \\ before & is also special (\\& → literal \ + matched text)
    // All other characters including \ pass through literally.
    let mut result = String::new();
    let chars: Vec<char> = replacement.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() && chars[i + 1] == '\\' {
            if i + 2 < chars.len() && chars[i + 2] == '&' {
                // \\& → literal \ + matched text
                result.push('\\');
                result.push_str(matched);
                i += 3;
            } else if i + 2 < chars.len() {
                // \\ followed by more chars → literal \ (consume pair)
                result.push('\\');
                i += 2;
            } else {
                // \\ at end of replacement → keep both (gawk compat)
                result.push('\\');
                result.push('\\');
                i += 2;
            }
        } else if chars[i] == '\\' && i + 1 < chars.len() && chars[i + 1] == '&' {
            // \& → literal &
            result.push('&');
            i += 2;
        } else if chars[i] == '&' {
            // & → matched text
            result.push_str(matched);
            i += 1;
        } else {
            result.push(chars[i]);
            i += 1;
        }
    }
    result
}

/// Replacement for gensub: supports & \\ \& and \1..\9 backreferences
pub fn gensub_replace(replacement: &str, caps: &regex::Captures) -> String {
    let mut result = String::new();
    let chars: Vec<char> = replacement.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' {
            i += 1;
            if i < chars.len() {
                if chars[i] == '&' {
                    result.push('&');
                } else if chars[i] == '\\' {
                    result.push('\\');
                } else if chars[i].is_ascii_digit() {
                    let n = (chars[i] as u32 - '0' as u32) as usize;
                    if let Some(m) = caps.get(n) {
                        result.push_str(m.as_str());
                    }
                } else {
                    result.push('\\');
                    result.push(chars[i]);
                }
            }
            i += 1;
        } else if chars[i] == '&' {
            result.push_str(&caps[0]);
            i += 1;
        } else {
            result.push(chars[i]);
            i += 1;
        }
    }
    result
}

pub fn format_scientific(n: f64, prec: usize, upper: bool) -> String {
    if n.is_nan() {
        let s = if upper { "NAN" } else { "nan" };
        return if n.is_sign_negative() {
            format!("-{s}")
        } else {
            s.to_string()
        };
    }
    if n.is_infinite() {
        let s = if upper { "INF" } else { "inf" };
        return if n < 0.0 {
            format!("-{s}")
        } else {
            s.to_string()
        };
    }
    if n == 0.0 {
        let e_char = if upper { 'E' } else { 'e' };
        return format!("0.{:0>width$}{e_char}+00", "", width = prec);
    }
    let sign = if n < 0.0 { "-" } else { "" };
    let n = n.abs();
    let exp = n.log10().floor() as i32;
    let mantissa = n / 10f64.powi(exp);
    let e_char = if upper { 'E' } else { 'e' };
    let exp_sign = if exp >= 0 { '+' } else { '-' };
    let exp_abs = exp.unsigned_abs();
    format!(
        "{sign}{mantissa:.prec$}{e_char}{exp_sign}{exp_abs:02}",
        prec = prec
    )
}

pub fn format_g(n: f64, prec: usize, upper: bool) -> String {
    if n.is_nan() {
        let s = if upper { "NAN" } else { "nan" };
        return if n.is_sign_negative() {
            format!("-{s}")
        } else {
            s.to_string()
        };
    }
    if n.is_infinite() {
        let s = if upper { "INF" } else { "inf" };
        return if n < 0.0 {
            format!("-{s}")
        } else {
            s.to_string()
        };
    }
    if n == 0.0 {
        return "0".to_string();
    }
    let exp = n.abs().log10().floor() as i32;
    if exp >= -(prec as i32) && exp < prec as i32 {
        // Use fixed notation
        let decimal_places = if prec as i32 - 1 - exp > 0 {
            (prec as i32 - 1 - exp) as usize
        } else {
            0
        };
        let s = format!("{n:.prec$}", prec = decimal_places);
        // Trim trailing zeros
        if s.contains('.') {
            let s = s.trim_end_matches('0');
            let s = s.trim_end_matches('.');
            s.to_string()
        } else {
            s
        }
    } else {
        // Use scientific notation
        let p = if prec > 0 { prec - 1 } else { 0 };
        format_scientific(n, p, upper)
    }
}

/// Like format_g but with # flag: don't strip trailing zeros, always show decimal point
pub fn format_g_alt(n: f64, prec: usize, upper: bool) -> String {
    if n.is_nan() {
        let s = if upper { "NAN" } else { "nan" };
        return if n.is_sign_negative() {
            format!("-{s}")
        } else {
            s.to_string()
        };
    }
    if n.is_infinite() {
        let s = if upper { "INF" } else { "inf" };
        return if n < 0.0 {
            format!("-{s}")
        } else {
            s.to_string()
        };
    }
    if n == 0.0 {
        if prec <= 1 {
            return "0.".to_string();
        }
        return format!("0.{:0>width$}", "", width = prec - 1);
    }
    let exp = n.abs().log10().floor() as i32;
    if exp >= -(prec as i32) && exp < prec as i32 {
        let decimal_places = if prec as i32 - 1 - exp > 0 {
            (prec as i32 - 1 - exp) as usize
        } else {
            0
        };
        let s = format!("{n:.prec$}", prec = decimal_places);
        // # flag: keep trailing zeros and decimal point
        if !s.contains('.') { format!("{s}.") } else { s }
    } else {
        let p = if prec > 0 { prec - 1 } else { 0 };
        format_scientific(n, p, upper)
    }
}

/// Whether `OFMT` and `CONVFMT` can be this: one conversion of a floating point number and nothing else.
pub fn is_number_format(format: &str) -> bool {
    let digits = |c: char| c.is_ascii_digit();
    let Some(rest) = format.strip_prefix('%') else {
        return false;
    };
    let rest = rest.trim_start_matches([' ', '+', '-', '#', '\'']);
    let rest = rest.trim_start_matches(digits);
    let rest = rest
        .strip_prefix('.')
        .map_or(rest, |precision| precision.trim_start_matches(digits));
    matches!(rest, "e" | "f" | "g" | "E" | "F" | "G")
}
