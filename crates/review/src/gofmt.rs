//! The few Go library behaviours the review formats depend on: `%q` quoting, string
//! unquoting, case folding, lexical path cleaning and RFC 3339 times. Prompts, messages and
//! files must read as the Go tool wrote them.

use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Go's `strconv.Quote` (`%q`): a double-quoted string with Go escapes, printable
/// characters kept as they are.
pub(crate) fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            _ if is_print(c) => out.push(c),
            '\x07' => out.push_str("\\a"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x0b' => out.push_str("\\v"),
            _ if (c as u32) < 0x20 || c == '\x7f' => out.push_str(&format!("\\x{:02x}", c as u32)),
            _ if (c as u32) < 0x10000 => out.push_str(&format!("\\u{:04x}", c as u32)),
            _ => out.push_str(&format!("\\U{:08x}", c as u32)),
        }
    }
    out.push('"');
    out
}

/// `strconv.IsPrint`: letters, marks, numbers, punctuation, symbols and the ASCII space.
/// Without Go's tables this knows every control, format, separator and private-use
/// character, not which code points are unassigned: those are taken as printable.
fn is_print(c: char) -> bool {
    let n = c as u32;
    if n < 0x7f {
        return n >= 0x20;
    }
    !matches!(n,
        0x7f..=0xa0 | 0xad | 0x600..=0x605 | 0x61c | 0x6dd | 0x70f | 0x890..=0x891 | 0x8e2
        | 0x1680 | 0x180e | 0x2000..=0x200f | 0x2028..=0x202f | 0x205f..=0x2064 | 0x2066..=0x206f
        | 0x3000 | 0xd800..=0xf8ff | 0xfdd0..=0xfdef | 0xfeff | 0xfff9..=0xfffb | 0x110bd | 0x110cd
        | 0x13430..=0x1343f | 0x1bca0..=0x1bca3 | 0x1d173..=0x1d17a | 0xe0001 | 0xe0020..=0xe007f
        | 0xf0000..=0x10ffff)
        && n & 0xfffe != 0xfffe
}

/// Go's `strconv.Unquote` for a double-quoted string; `None` where Go returns an error.
pub(crate) fn unquote_double(s: &str) -> Option<String> {
    let inner = s.strip_prefix('"')?.strip_suffix('"')?;
    if inner.contains('\n') {
        return None;
    }
    if !inner.contains('\\') && !inner.contains('"') {
        return Some(inner.to_string());
    }
    let mut out: Vec<u8> = Vec::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    let push = |out: &mut Vec<u8>, c: char| {
        let mut buf = [0; 4];
        out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
    };
    let digits =
        |chars: &mut std::iter::Peekable<std::str::Chars>, n: usize, radix: u32| -> Option<u32> {
            let mut v = 0u32;
            for _ in 0..n {
                v = v
                    .checked_mul(radix)?
                    .checked_add(chars.next()?.to_digit(radix)?)?;
            }
            Some(v)
        };
    while let Some(c) = chars.next() {
        match c {
            '"' => return None,
            '\\' => {
                let e = chars.next()?;
                match e {
                    'a' => out.push(7),
                    'b' => out.push(8),
                    'f' => out.push(12),
                    'n' => out.push(b'\n'),
                    'r' => out.push(b'\r'),
                    't' => out.push(b'\t'),
                    'v' => out.push(11),
                    '\\' => out.push(b'\\'),
                    '"' => out.push(b'"'),
                    'x' => out.push(digits(&mut chars, 2, 16)? as u8),
                    '0'..='7' => {
                        let rest = digits(&mut chars, 2, 8)?;
                        let v = e.to_digit(8)? * 64 + rest;
                        if v > 255 {
                            return None;
                        }
                        out.push(v as u8);
                    }
                    'u' => push(&mut out, char::from_u32(digits(&mut chars, 4, 16)?)?),
                    'U' => push(&mut out, char::from_u32(digits(&mut chars, 8, 16)?)?),
                    _ => return None,
                }
            }
            c => push(&mut out, c),
        }
    }
    Some(
        String::from_utf8(out)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()),
    )
}

/// `strings.EqualFold` against an ASCII word: ASCII case, and the two non-ASCII letters
/// whose simple case folding reaches ASCII (the Kelvin sign and the long s).
pub(crate) fn equal_fold_ascii(s: &str, ascii: &str) -> bool {
    let fold = |c: char| match c {
        '\u{212a}' => 'k',
        '\u{17f}' => 's',
        c => c.to_ascii_lowercase(),
    };
    s.chars()
        .map(fold)
        .eq(ascii.chars().map(|c| c.to_ascii_lowercase()))
}

/// Go's `filepath.Abs`: joined to the working directory and cleaned lexically.
pub(crate) fn abs(path: &Path) -> std::io::Result<PathBuf> {
    if path.is_absolute() {
        return Ok(clean(path));
    }
    Ok(clean(&getwd()?.join(path)))
}

/// Go's `os.Getwd`: `$PWD` when it names the working directory, which keeps the path a
/// symlink gave it.
fn getwd() -> std::io::Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    #[cfg(unix)]
    if let Some(pwd) = std::env::var_os("PWD")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(a), Ok(b)) = (std::fs::metadata(&pwd), std::fs::metadata(&cwd))
            && a.dev() == b.dev()
            && a.ino() == b.ino()
        {
            return Ok(pwd);
        }
    }
    Ok(cwd)
}

/// Go's `filepath.Join(dir, rel)`: concatenated and cleaned, so an absolute `rel` stays
/// under `dir` (where `Path::join` would replace it).
pub(crate) fn join_path(dir: &Path, rel: &str) -> PathBuf {
    if dir.as_os_str().is_empty() {
        return clean(Path::new(rel));
    }
    let mut s = dir.as_os_str().to_owned();
    s.push("/");
    s.push(rel);
    clean(Path::new(&s))
}

/// Go's `filepath.Clean`: `.` and `..` resolved lexically, no trailing separator.
pub(crate) fn clean(path: &Path) -> PathBuf {
    let mut out: Vec<Component> = Vec::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => match out.last() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir) => {}
                _ => out.push(c),
            },
            c => out.push(c),
        }
    }
    if out.is_empty() {
        return PathBuf::from(".");
    }
    out.iter().collect()
}

/// Go's `filepath.Join` of a directory and a relative path, as a string.
pub(crate) fn join(dir: &str, rel: &str) -> String {
    path_str(&clean(&Path::new(dir).join(rel)))
}

/// The path as the Go tool printed it.
pub(crate) fn path_str(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Seconds and nanoseconds since the Unix epoch.
pub(crate) fn now() -> (i64, u32) {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        Err(_) => (0, 0),
    }
}

/// `time.Time.Format(time.RFC3339)` in UTC.
pub(crate) fn rfc3339(secs: i64) -> String {
    let (y, mo, d, h, mi, s) = civil(secs);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

/// `time.Time` as `encoding/json` writes it: RFC 3339 with the fraction's trailing zeros cut.
pub(crate) fn rfc3339_nano(secs: i64, nanos: u32) -> String {
    let (y, mo, d, h, mi, s) = civil(secs);
    let mut frac = String::new();
    if nanos > 0 {
        frac = format!(".{nanos:09}");
        while frac.ends_with('0') {
            frac.pop();
        }
    }
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}{frac}Z")
}

/// `Format("15:04 UTC")` of a time in UTC.
pub(crate) fn hh_mm_utc(secs: i64) -> String {
    let (_, _, _, h, mi, _) = civil(secs);
    format!("{h:02}:{mi:02} UTC")
}

/// Parses an RFC 3339 time (`Z` or a numeric offset, optional fraction) to Unix seconds.
pub(crate) fn parse_rfc3339(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 20
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let part = s.get(r)?;
        if part.bytes().all(|c| c.is_ascii_digit()) {
            part.parse().ok()
        } else {
            None
        }
    };
    let (y, mo, d, h, mi, sec) = (
        num(0..4)?,
        num(5..7)?,
        num(8..10)?,
        num(11..13)?,
        num(14..16)?,
        num(17..19)?,
    );
    if !(1..=12).contains(&mo) || d < 1 || d > days_in_month(y, mo) || h > 23 || mi > 59 || sec > 59
    {
        return None;
    }
    let mut rest = &s[19..];
    if let Some(f) = rest.strip_prefix('.') {
        let n = f.bytes().take_while(u8::is_ascii_digit).count();
        if n == 0 {
            return None;
        }
        rest = &f[n..];
    }
    let offset = match rest {
        "Z" => 0,
        _ => {
            let o = rest.as_bytes();
            if o.len() != 6
                || !matches!(o[0], b'+' | b'-')
                || o[3] != b':'
                || !o[1..3].iter().chain(&o[4..6]).all(u8::is_ascii_digit)
            {
                return None;
            }
            let oh: i64 = rest[1..3].parse().ok()?;
            let om: i64 = rest[4..6].parse().ok()?;
            if oh > 23 || om > 59 {
                return None;
            }
            let v = oh * 3600 + om * 60;
            if o[0] == b'-' { -v } else { v }
        }
    };
    Some(days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + sec - offset)
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        2 if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

// Howard Hinnant's civil calendar algorithms, valid far beyond the years used here.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil(secs: i64) -> (i64, i64, i64, i64, i64, i64) {
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    (y, m, d, rem / 3600, rem % 3600 / 60, rem % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_matches_go() {
        for (s, want) in [
            ("plain", r#""plain""#),
            ("it's \"x\" \\ y", r#""it's \"x\" \\ y""#),
            ("tab\there\nnl\x01\x7f", r#""tab\there\nnl\x01\x7f""#),
            ("äöü 漢字 🙂", "\"äöü 漢字 🙂\""),
            ("zero\u{200b}width\u{a0}", r#""zero\u200bwidth\u00a0""#),
            ("\u{e000}\u{f0000}", r#""\ue000\U000f0000""#),
        ] {
            assert_eq!(quote(s), want, "{s:?}");
        }
    }

    #[test]
    fn unquote_matches_go() {
        assert_eq!(unquote_double(r#""a\tb""#).as_deref(), Some("a\tb"));
        assert_eq!(
            unquote_double(r#""\u00e4\x41\101""#).as_deref(),
            Some("äAA")
        );
        assert_eq!(unquote_double(r#""\xc3\xa4""#).as_deref(), Some("ä"));
        assert_eq!(unquote_double(r#""a"b""#), None);
        assert_eq!(unquote_double(r#""\'""#), None);
        assert_eq!(unquote_double(r#""\ud800""#), None);
        assert_eq!(unquote_double(r#""\400""#), None);
        assert_eq!(unquote_double(r#""plain""#).as_deref(), Some("plain"));
    }

    #[test]
    fn times() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(
            rfc3339_nano(1_700_000_000, 500_000_000),
            "2023-11-14T22:13:20.5Z"
        );
        assert_eq!(rfc3339_nano(1_700_000_000, 0), "2023-11-14T22:13:20Z");
        assert_eq!(parse_rfc3339("2023-11-14T22:13:20.5Z"), Some(1_700_000_000));
        assert_eq!(
            parse_rfc3339("2023-11-14T23:13:20+01:00"),
            Some(1_700_000_000)
        );
        let zero = parse_rfc3339("0001-01-01T00:00:00Z").unwrap();
        assert_eq!(rfc3339(zero), "0001-01-01T00:00:00Z");
        assert_eq!(hh_mm_utc(zero), "00:00 UTC");
        assert_eq!(parse_rfc3339("2023-02-30T00:00:00Z"), None);
        for bad in [
            "2023-11-14t22:13:20Z",
            "2023-11-14T22:13:20z",
            "2023-11-14T22:13:20+24:00",
            "2023-11-14T22:13:20+01:60",
        ] {
            assert_eq!(parse_rfc3339(bad), None, "{bad}");
        }
    }

    #[test]
    fn clean_matches_go() {
        for (p, want) in [
            ("/a/b/../c/./d/", "/a/c/d"),
            ("/../a", "/a"),
            ("a/../..", ".."),
            ("", "."),
        ] {
            assert_eq!(clean(Path::new(p)), PathBuf::from(want), "{p}");
        }
        assert!(equal_fold_ascii("BLOC\u{212a}ER", "blocker"));
        assert_eq!(
            join_path(Path::new("/r"), "/abs/x.go"),
            PathBuf::from("/r/abs/x.go")
        );
        assert_eq!(
            join_path(Path::new("/r"), "a/../x.go"),
            PathBuf::from("/r/x.go")
        );
        assert_eq!(join_path(Path::new(""), "./x.go"), PathBuf::from("x.go"));
        assert!(!equal_fold_ascii("block", "blocker"));
    }
}
