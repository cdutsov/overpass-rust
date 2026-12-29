//! Number recognition and formatting with the C library semantics the C++
//! evaluators rely on (`strtoll`, `strtod`, `%.14g`, `%.Nf`).
//! See docs/spec/evaluators.md §1.

fn is_c_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// `strtoll(s, &end, 0)` consuming the whole string; overflow saturates.
/// Unlike in C++, a leading zero does not mean octal: `ref=010` is 10.
pub fn int(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.is_empty() {
        return None;
    }
    let mut i = 0;
    while i < b.len() && is_c_space(b[i]) {
        i += 1;
    }
    let neg = match b.get(i) {
        Some(b'-') => {
            i += 1;
            true
        }
        Some(b'+') => {
            i += 1;
            false
        }
        _ => false,
    };
    let (base, mut j) = if b.get(i) == Some(&b'0')
        && matches!(b.get(i + 1), Some(b'x' | b'X'))
        && b.get(i + 2).is_some_and(|c| c.is_ascii_hexdigit())
    {
        (16u32, i + 2)
    } else if b.get(i) == Some(&b'0')
        && matches!(b.get(i + 1), Some(b'b' | b'B'))
        && matches!(b.get(i + 2), Some(b'0' | b'1'))
    {
        // glibc >= 2.38 (C23) accepts binary literals; the reference build does.
        (2, i + 2)
    } else {
        (10, i)
    };
    let start = j;
    let mut v: u128 = 0;
    while j < b.len() {
        let Some(d) = (b[j] as char).to_digit(base) else {
            break;
        };
        v = (v * base as u128 + d as u128).min(1 << 64);
        j += 1;
    }
    if j == start || j != b.len() {
        return None;
    }
    Some(if neg {
        if v > 1u128 << 63 {
            i64::MIN
        } else {
            (v as i128).wrapping_neg() as i64
        }
    } else if v > i64::MAX as u128 {
        i64::MAX
    } else {
        v as i64
    })
}

fn trim_c_space(s: &str) -> &str {
    s.trim_start_matches(|c: char| c.is_ascii() && is_c_space(c as u8))
}

/// Longest prefix accepted by `strtod`: (value, bytes consumed, range error).
fn strtod_prefix(s: &str) -> Option<(f64, usize, bool)> {
    let t = trim_c_space(s);
    let neg = t.starts_with('-');
    let t = t.strip_prefix(['+', '-']).unwrap_or(t);
    let (v, len, erange) = infinity(t)
        .or_else(|| nan(t))
        .or_else(|| hex(t))
        .or_else(|| decimal(t))?;
    Some((if neg { -v } else { v }, s.len() - t.len() + len, erange))
}

fn has_prefix(s: &str, word: &str) -> bool {
    s.get(..word.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(word))
}

fn infinity(s: &str) -> Option<(f64, usize, bool)> {
    let word = ["infinity", "inf"].into_iter().find(|w| has_prefix(s, w))?;
    Some((f64::INFINITY, word.len(), false))
}

/// `nan` or `nan(letters_and_digits)`.
fn nan(s: &str) -> Option<(f64, usize, bool)> {
    if !has_prefix(s, "nan") {
        return None;
    }
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let rest = s[3..]
        .strip_prefix('(')
        .and_then(|t| t.trim_start_matches(word).strip_prefix(')'));
    Some((f64::NAN, rest.map_or(3, |t| s.len() - t.len()), false))
}

fn hex(s: &str) -> Option<(f64, usize, bool)> {
    let t = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))?;
    let len = mantissa(t, 16);
    if len == 0 {
        // "0x" without digits: only the "0" is consumed.
        return Some((0.0, 1, false));
    }
    let (mant, t) = t.split_at(len);
    let exp = &t[..exponent(t, ['p', 'P'])];
    let e = exp.bytes().filter(u8::is_ascii_digit).fold(0i32, |e, c| {
        e.saturating_mul(10).saturating_add((c - b'0') as i32)
    });
    let e = if exp.contains('-') { -e } else { e };
    let fraction = mant.split_once('.').map_or(0, |(_, f)| f.len() as i32);
    let mant = mant
        .chars()
        .filter_map(|c| c.to_digit(16))
        .fold(0.0, |v, d| v * 16.0 + d as f64);
    let v = mant * 2f64.powi(e.saturating_sub(4 * fraction));
    Some((v, 2 + len + exp.len(), v.is_infinite()))
}

pub(crate) fn decimal_prefix(s: &str) -> Option<(usize, usize)> {
    let mant = mantissa(s, 10);
    if mant == 0 {
        return None;
    }
    Some((mant, mant + exponent(&s[mant..], ['e', 'E'])))
}

fn decimal(s: &str) -> Option<(f64, usize, bool)> {
    let (mant, len) = decimal_prefix(s)?;
    let v: f64 = s[..len].parse().ok()?;
    let tiny = v == 0.0 || v.is_subnormal();
    let erange = v.is_infinite() || (tiny && s[..mant].contains(|c: char| matches!(c, '1'..='9')));
    Some((v, len, erange))
}

/// Length of the digits at the start of `s`, with a point before, between or after them. 0 without a digit.
fn mantissa(s: &str, radix: u32) -> usize {
    let digits = |s: &str| s.len() - s.trim_start_matches(|c: char| c.is_digit(radix)).len();
    let int = digits(s);
    match s[int..].strip_prefix('.').map(digits) {
        Some(0) if int == 0 => 0,
        Some(n) => int + 1 + n,
        None => int,
    }
}

/// Length of the exponent at the start of `s`: a letter, a sign and digits. 0 without a digit.
fn exponent(s: &str, letter: [char; 2]) -> usize {
    let Some(t) = s.strip_prefix(letter) else {
        return 0;
    };
    let t = t.strip_prefix(['+', '-']).unwrap_or(t);
    let rest = t.trim_start_matches(|c: char| c.is_ascii_digit());
    if rest.len() == t.len() {
        0
    } else {
        s.len() - rest.len()
    }
}

/// `strtod` consuming the whole string (range errors ignored).
pub fn dbl(s: &str) -> Option<f64> {
    if s.is_empty() {
        return None;
    }
    let (v, n, _) = strtod_prefix(s)?;
    (n == s.len()).then_some(v)
}

/// `strtod` on a prefix, failing on range errors.
pub fn pdbl(s: &str) -> Option<f64> {
    if s.is_empty() {
        return None;
    }
    let (v, n, erange) = strtod_prefix(s)?;
    (n > 0 && !erange).then_some(v)
}

/// Text after a leading number, without the whitespace that follows it.
pub fn suffix(s: &str) -> String {
    match strtod_prefix(s) {
        Some((_, n, false)) if n > 0 => trim_c_space(&s[n..]).to_string(),
        _ => String::new(),
    }
}

fn nan_inf(x: f64) -> Option<String> {
    if x.is_nan() {
        return Some(if x.is_sign_negative() {
            "-nan".into()
        } else {
            "nan".into()
        });
    }
    if x.is_infinite() {
        return Some(if x > 0.0 { "inf".into() } else { "-inf".into() });
    }
    None
}

/// `printf("%.14g", x)`.
pub fn g14(x: f64) -> String {
    if let Some(s) = nan_inf(x) {
        return s;
    }
    if x == 0.0 {
        return if x.is_sign_negative() {
            "-0".into()
        } else {
            "0".into()
        };
    }
    let sci = format!("{:.13e}", x);
    let (mant, exp) = sci.split_once('e').unwrap();
    let e: i32 = exp.parse().unwrap();
    if !(-4..14).contains(&e) {
        let m = strip_zeros(mant);
        return format!("{m}e{}{:02}", if e < 0 { '-' } else { '+' }, e.abs());
    }
    strip_zeros(&format!("{:.*}", (13 - e) as usize, x)).to_string()
}

fn strip_zeros(s: &str) -> &str {
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.')
    } else {
        s
    }
}

/// `printf("%.{p}f", x)`.
pub fn fix(x: f64, p: usize) -> String {
    if let Some(s) = nan_inf(x) {
        return s;
    }
    format!("{:.*}", p, x)
}

/// Truthiness of an evaluator value.
pub fn truthy(s: &str) -> bool {
    match dbl(s) {
        Some(v) => v != 0.0,
        None => !s.is_empty(),
    }
}

/// `date()` encoding; `None` for invalid dates ("NaD").
pub fn date(s: &str) -> Option<f64> {
    let b = s.as_bytes();
    let mut parts = [0u32; 6];
    let mut i = 0;
    for p in parts.iter_mut() {
        while i < b.len() && !b[i].is_ascii_digit() {
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        let mut v: u32 = 0;
        while i < b.len() && b[i].is_ascii_digit() {
            v = v.wrapping_mul(10).wrapping_add((b[i] - b'0') as u32);
            i += 1;
        }
        *p = v;
    }
    let [y, mo, d, h, mi, se] = parts;
    if y < 1000 || mo > 12 || d > 31 || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    Some(
        y as f64
            + mo as f64 / 16.0
            + d as f64 / (16.0 * 32.0)
            + h as f64 / (16.0 * 32.0 * 32.0)
            + mi as f64 / (16.0 * 32.0 * 32.0 * 64.0)
            + se as f64 / (16.0 * 32.0 * 32.0 * 64.0 * 64.0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn int_semantics() {
        assert_eq!(int("010"), Some(10));
        assert_eq!(int("-007"), Some(-7));
        assert_eq!(int("000"), Some(0));
        assert_eq!(int("0x10"), Some(16));
        assert_eq!(int("0b11"), Some(3));
        assert_eq!(int("08"), Some(8));
        assert_eq!(int("0x"), None);
        assert_eq!(int(" 7"), Some(7));
        assert_eq!(int("7 "), None);
        assert_eq!(int("+5"), Some(5));
        assert_eq!(int("1e3"), None);
        assert_eq!(int("99999999999999999999"), Some(i64::MAX));
        assert_eq!(int("-99999999999999999999"), Some(i64::MIN));
        assert_eq!(int("0"), Some(0));
        assert_eq!(int(""), None);
        assert_eq!(int("-"), None);
    }

    #[test]
    fn dbl_semantics() {
        assert_eq!(dbl("08"), Some(8.0));
        assert_eq!(dbl("1e3"), Some(1000.0));
        assert!(dbl("NaN").unwrap().is_nan());
        assert_eq!(dbl("-Infinity"), Some(f64::NEG_INFINITY));
        assert_eq!(dbl("1."), Some(1.0));
        assert_eq!(dbl(".5"), Some(0.5));
        assert_eq!(dbl("0x1p3"), Some(8.0));
        assert_eq!(dbl("0x1.8P+1"), Some(3.0));
        assert_eq!(dbl("-0x.8p-1"), Some(-0.25));
        assert_eq!(dbl("0x.1p-2147483648"), Some(0.0));
        assert_eq!(dbl("0x1p"), None);
        assert_eq!(pdbl("0xg"), Some(0.0));
        assert!(dbl("-nan(a_1)").unwrap().is_nan());
        assert_eq!(dbl("nan(a-1)"), None);
        assert_eq!(dbl("NaD"), None);
        assert_eq!(dbl("7 "), None);
        assert_eq!(pdbl("information"), Some(f64::INFINITY));
        assert!(pdbl("nano").unwrap().is_nan());
        assert_eq!(pdbl("5.5m"), Some(5.5));
        assert_eq!(pdbl("1e"), Some(1.0));
        assert_eq!(pdbl("-."), None);
        assert_eq!(pdbl(".e1"), None);
        assert_eq!(pdbl("1e400"), None);
    }

    #[test]
    fn suffix_cases() {
        for (i, o) in [
            ("", ""),
            ("1e100", ""),
            ("5.5m", "m"),
            ("200 ", ""),
            ("40 m/s", "m/s"),
            ("4 2", "2"),
            ("3,14", ",14"),
            ("1e", "e"),
            ("9 3/4", "3/4"),
            ("abc", ""),
        ] {
            assert_eq!(suffix(i), o, "{i}");
        }
    }

    #[test]
    #[allow(clippy::approx_constant)]
    fn g14_cases() {
        for (v, o) in [
            (8.0 / 9.0, "0.88888888888889"),
            (1e14, "1e+14"),
            (0.1 + 0.2, "0.3"),
            (123456789012345.0, "1.2345678901234e+14"),
            (2.0, "2"),
            (99999999999999.5, "1e+14"),
            (12345678901234.5, "12345678901234"),
            (1e12, "1000000000000"),
            (1e-4, "0.0001"),
            (3.14159265358979, "3.1415926535898"),
            (1e-5, "1e-05"),
            (5e-324, "4.9406564584125e-324"),
            (-0.0, "-0"),
            (f64::MAX, "1.7976931348623e+308"),
        ] {
            assert_eq!(g14(v), o, "{v}");
        }
        assert_eq!(fix(0.0625, 3), "0.062");
        assert_eq!(fix(2.5, 0), "2");
        assert_eq!(fix(3.5, 0), "4");
        assert_eq!(fix(1.0005, 3), "1.000");
    }

    #[test]
    fn truthiness() {
        for s in ["", "0", "0.0", "-0", " 0", "0x0", "0e5"] {
            assert!(!truthy(s), "{s:?}");
        }
        for s in ["false", "0 ", "1", "abc", "NaN", "inf", "no"] {
            assert!(truthy(s), "{s:?}");
        }
    }

    #[test]
    fn dates() {
        assert_eq!(date("2006").map(g14), Some("2006".into()));
        assert_eq!(date("2012-09-13").map(g14), Some("2012.587890625".into()));
        assert_eq!(
            date("2013-01-02T12:30:45Z").map(g14),
            Some("2013.0671679527".into())
        );
        assert_eq!(date("christmas_day"), None);
    }
}
