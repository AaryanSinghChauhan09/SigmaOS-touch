//! Faithful port of the GNU coreutils touch(1) support core:
//! quotearg locale/shell quoting for diagnostics, errno_str,
//! posixtime (-t and obsolete operand parsing), posix2_version,
//! a documented parse_datetime subset for -d, and the touch()
//! per-file engine (fd_reopen/fdutimensat semantics). unsafe is
//! confined to this file's FFI blocks.
#![allow(missing_docs)]

use std::sync::OnceLock;

// ------------------------------------------------------------------
// Locale detection (gnulib gettext_quote / MB_CUR_MAX)
// ------------------------------------------------------------------

/// Whether the locale codeset is UTF-8 (single-byte locales get ''
/// quotes and per-byte isprint checks, like MB_CUR_MAX == 1).
pub fn is_utf8_locale() -> bool {
    static UTF8: OnceLock<bool> = OnceLock::new();
    *UTF8.get_or_init(|| {
        // SAFETY: one-time locale probe at first use.
        unsafe {
            libc::setlocale(libc::LC_ALL, c"".as_ptr());
            let cs = libc::nl_langinfo(libc::CODESET);
            if cs.is_null() {
                return false;
            }
            let v = std::ffi::CStr::from_ptr(cs).to_string_lossy();
            let u = v.to_ascii_uppercase();
            u.contains("UTF-8") || u.contains("UTF8")
        }
    })
}

fn unibyte_locale() -> bool {
    !is_utf8_locale()
}

// ------------------------------------------------------------------
// quotearg: faithful port of quotearg_buffer_restyled for the styles
// pathchk needs (shell_escape+colon, shell_escape_always, locale).
// ------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum QStyle {
    /// Resolved shell_always_quoting_style (all shell styles resolve
    /// to this inside quotearg_buffer_restyled).
    ShellAlways,
    /// c_quoting_style (single-quote restyle).
    CQuote,
    /// locale_quoting_style.
    Locale,
}

struct QState {
    out: Vec<u8>,
    elide: bool,
    style: QStyle,
    escaping: bool,
    pending_shell_escape_end: bool,
    encountered_single_quote: bool,
    all_compat: bool,
    unibyte: bool,
    qtt_colon: bool,
}

impl QState {
    #[inline]
    fn store(&mut self, c: u8) {
        self.out.push(c);
    }

    /// START_ESC — Err means C `goto force_outer_quoting_style`.
    fn start_esc(&mut self) -> Result<(), ()> {
        if self.elide {
            return Err(());
        }
        self.escaping = true;
        if self.style == QStyle::ShellAlways && !self.pending_shell_escape_end {
            self.store(b'\'');
            self.store(b'$');
            self.store(b'\'');
            self.pending_shell_escape_end = true;
        }
        self.store(b'\\');
        Ok(())
    }

    /// END_ESC — runs before every store_c.
    fn end_esc(&mut self) {
        if self.pending_shell_escape_end && !self.escaping {
            self.store(b'\'');
            self.store(b'\'');
            self.pending_shell_escape_end = false;
        }
    }
}

/// UTF-8 quote marks for locale_quoting_style (gettext_quote fallback).
fn locale_quotes() -> (&'static [u8], &'static [u8]) {
    if is_utf8_locale() {
        ("\u{2018}".as_bytes(), "\u{2019}".as_bytes())
    } else {
        (b"'", b"'")
    }
}

/// scan one char / multibyte sequence: (length, printable)
fn scan_mb(arg: &[u8], i: usize, unibyte: bool) -> (usize, bool) {
    if unibyte {
        let c = arg[i];
        return (1, (0x20..=0x7e).contains(&c));
    }
    let rest = &arg[i..];
    match std::str::from_utf8(rest) {
        Ok(s) => {
            let ch = s.chars().next().unwrap();
            (ch.len_utf8(), is_c32print(ch))
        }
        Err(e) => {
            let v = e.valid_up_to();
            if v > 0 {
                let ch = std::str::from_utf8(&rest[..v])
                    .unwrap()
                    .chars()
                    .next()
                    .unwrap();
                (ch.len_utf8(), is_c32print(ch))
            } else {
                (1, false)
            }
        }
    }
}

extern "C" {
    /// POSIX iswprint(3); wint_t is u32 on Linux.
    fn iswprint(wc: u32) -> i32;
}

/// gnulib c32isprint on glibc/Linux resolves to the system iswprint(3)
/// under the (already set) locale.
fn is_c32print(ch: char) -> bool {
    // SAFETY: iswprint is always safe to call; the locale was set by
    // is_utf8_locale() before any multibyte scan.
    unsafe { iswprint(ch as u32) != 0 }
}

/// Result of one quotearg_buffer_restyled pass: output bytes plus the
/// state variables that persist across C's `goto process_input`
/// re-run (pending_shell_escape_end, encountered_single_quote,
/// all_c_and_shell_quote_compat are declared before the label in
/// coreutils 9.4's quotearg.c and therefore carry over).
#[derive(Default)]
pub struct QResult {
    out: Vec<u8>,
    pending_end: bool,
    all_compat: bool,
    encountered_sq: bool,
}

/// One pass of quotearg_buffer_restyled.
/// `pending0` seeds pending_shell_escape_end (nonzero only on the
/// C-faithful re-run after the single-quote scan pass).
/// Err(()) == C `goto force_outer_quoting_style`.
fn quotearg_pass(
    arg: &[u8],
    elide: bool,
    style: QStyle,
    qtt_colon: bool,
    pending0: bool,
) -> Result<QResult, ()> {
    let n = arg.len();
    let (left_quote, right_quote) = if style == QStyle::Locale {
        locale_quotes()
    } else {
        (&b"'"[..], &b"'"[..])
    };
    // quote_string: c/shell styles use "'" (shell) or "\"" (c);
    // locale uses right_quote.
    let quote_string: &[u8] = match style {
        QStyle::CQuote => b"\"",
        QStyle::Locale => right_quote,
        _ => b"'",
    };
    // is_shell: C `quoting_style == shell_always_quoting_style` after
    // style resolution — true for both ShellAlways and CQuote? No:
    // CQuote is the literal c_quoting_style, not shell_always.
    let is_shell = style == QStyle::ShellAlways;

    let mut q = QState {
        out: Vec::new(),
        elide,
        style,
        escaping: false,
        pending_shell_escape_end: pending0,
        encountered_single_quote: false,
        all_compat: true,
        unibyte: unibyte_locale(),
        qtt_colon,
    };

    // ---- style-resolution switch ----
    match style {
        QStyle::CQuote => {
            if !elide {
                q.store(b'"');
            }
        }
        QStyle::Locale => {
            if !elide {
                for &b in left_quote {
                    q.store(b);
                }
            }
        }
        QStyle::ShellAlways => {
            if !elide {
                q.store(b'\'');
            }
        }
    }

    let mut i = 0usize;
    while i < n {
        q.escaping = false;
        let mut is_right_quote = false;
        // backslash_escapes && style != shell_always && quote_string_len
        // && memeq(arg+i, quote_string)
        if style != QStyle::ShellAlways
            && !quote_string.is_empty()
            && arg[i..].starts_with(quote_string)
        {
            if elide {
                return Err(());
            }
            is_right_quote = true;
        }

        let c = arg[i];
        let mut compat = false;
        let mut esc: Option<u8> = None;
        let mut mb: Option<(usize, bool)> = None;
        let mut pre: Option<&'static [u8]> = None;

        match c {
            0 => {
                q.start_esc()?;
                if style != QStyle::ShellAlways && i + 1 < n && arg[i + 1].is_ascii_digit() {
                    q.store(b'0');
                    q.store(b'0');
                }
                // c = '0' → store_c stores '0' after the escape prefix
                q.end_esc();
                q.store(b'0');
                if !compat {
                    q.all_compat = false;
                }
                i += 1;
                continue;
            }
            b'?' => {
                // trigraph split only for c_quoting_style with
                // QA_SPLIT_TRIGRAPHS — never set for our callers.
                if is_shell && elide {
                    return Err(());
                }
            }
            0x07 => esc = Some(b'a'),
            0x08 => esc = Some(b'b'),
            0x0c => esc = Some(b'f'),
            b'\n' => {
                if is_shell && elide {
                    return Err(());
                }
                esc = Some(b'n');
            }
            b'\r' => {
                if is_shell && elide {
                    return Err(());
                }
                esc = Some(b'r');
            }
            b'\t' => {
                if is_shell && elide {
                    return Err(());
                }
                esc = Some(b't');
            }
            0x0b => esc = Some(b'v'),
            b'\\' => {
                if is_shell {
                    if elide {
                        return Err(());
                    }
                    // goto store_c: raw backslash
                } else {
                    esc = Some(b'\\');
                }
            }
            b'{' | b'}' => {
                if n == 1 {
                    // isolated → falls into #/~ group → i==0 →
                    // space/special group
                    compat = true;
                    if is_shell && elide {
                        return Err(());
                    }
                }
            }
            b'#' | b'~' => {
                if i == 0 {
                    compat = true;
                    if is_shell && elide {
                        return Err(());
                    }
                }
            }
            b' ' => {
                compat = true;
                if is_shell && elide {
                    return Err(());
                }
            }
            b'!' | b'"' | b'$' | b'&' | b'(' | b')' | b'*' | b';' | b'<' | b'=' | b'>' | b'['
            | b'^' | b'`' | b'|' => {
                if is_shell && elide {
                    return Err(());
                }
            }
            b'\'' => {
                q.encountered_single_quote = true;
                compat = true;
                if is_shell {
                    if elide {
                        return Err(());
                    }
                    pre = Some(b"'\\'");
                    q.pending_shell_escape_end = false;
                }
            }
            b'%'
            | b'+'
            | b','
            | b'-'
            | b'.'
            | b'/'
            | b'0'..=b'9'
            | b'A'..=b'Z'
            | b']'
            | b'_'
            | b'a'..=b'z'
            | b':' => {
                compat = true;
            }
            _ => {
                mb = Some(scan_mb(arg, i, q.unibyte));
            }
        }

        if let Some((m, printable)) = mb {
            compat = printable;
            if 1 < m || (!printable) {
                // multibyte sequence or unprintable unibyte char
                let ilim = i + m;
                let mut j = i;
                let mut cc = arg[j];
                loop {
                    if !printable {
                        q.start_esc()?;
                        q.store(b'0' + (cc >> 6));
                        q.store(b'0' + ((cc >> 3) & 7));
                        cc = b'0' + (cc & 7);
                    } else if is_right_quote {
                        q.store(b'\\');
                        is_right_quote = false;
                    }
                    if ilim <= j + 1 {
                        break;
                    }
                    q.end_esc();
                    q.store(cc);
                    j += 1;
                    cc = arg[j];
                }
                q.end_esc();
                q.store(cc);
                if !compat {
                    q.all_compat = false;
                }
                i = j + 1;
                continue;
            }
        }

        // quote_these_too escape: consulted when
        // ((backslash_escapes && style != shell_always) || elide)
        // && quote_these_too && bit(c).  backslash_escapes and
        // quote_string_len are always true for our styles; only ':'
        // is ever flagged.
        if !is_right_quote && (!is_shell || elide) && q.qtt_colon && c == b':' {
            q.start_esc()?;
            q.end_esc();
            q.store(b':');
            if !compat {
                q.all_compat = false;
            }
            i += 1;
            continue;
        }

        if let Some(p) = pre {
            for &b in p {
                q.store(b);
            }
        }
        if esc.is_some() {
            q.start_esc()?;
        }
        q.end_esc();
        q.store(esc.unwrap_or(c));
        if !compat {
            q.all_compat = false;
        }
        i += 1;
    }

    if q.out.is_empty() && is_shell && elide {
        return Err(());
    }

    // closing quote_string
    if !elide {
        for &b in quote_string {
            q.store(b);
        }
    }
    Ok(QResult {
        out: q.out,
        pending_end: q.pending_shell_escape_end,
        all_compat: q.all_compat,
        encountered_sq: q.encountered_single_quote,
    })
}

/// Non-elide shell_always pass with the C-faithful single-quote
/// handling: a scan pass detects whether every character is compatible
/// with both C and shell quoting; if so the result is restyled to
/// c_quoting_style, otherwise the pass re-runs with
/// pending_shell_escape_end carried over from the scan.
fn quotearg_shell_full(arg: &[u8], qtt_colon: bool) -> Vec<u8> {
    let r = quotearg_pass(arg, false, QStyle::ShellAlways, qtt_colon, false).unwrap_or_default();
    if !r.encountered_sq {
        return r.out;
    }
    if r.all_compat {
        return quotearg_pass(arg, false, QStyle::CQuote, qtt_colon, false)
            .map(|x| x.out)
            .unwrap_or_default();
    }
    quotearg_pass(arg, false, QStyle::ShellAlways, qtt_colon, r.pending_end)
        .map(|x| x.out)
        .unwrap_or_default()
}

/// quotef(): shell-escape quoting with ':' in quote_these_too.
/// Used for file-name diagnostics (coreutils quotef).
pub fn quotef(name: &[u8]) -> Vec<u8> {
    match quotearg_pass(name, true, QStyle::ShellAlways, true, false) {
        Ok(v) => v.out,
        Err(()) => quotearg_shell_full(name, false),
    }
}

/// quoteaf(): shell_escape_always_quoting_style — always '…' quoted,
/// restyled to "…" when a single quote is the only problem.
pub fn quoteaf(name: &[u8]) -> Vec<u8> {
    quotearg_shell_full(name, false)
}

/// quote(): locale_quoting_style — always quoted, C-style escapes.
pub fn quote_locale(name: &[u8]) -> Vec<u8> {
    quotearg_pass(name, false, QStyle::Locale, false, false)
        .map(|x| x.out)
        .unwrap_or_default()
}
/// Mirrors gnulib `emit_ancillary_info`: returns true when the
/// effective LC_MESSAGES locale name starts with "en_" (English
/// locales suppress the --help translation-bugs line). Applies
/// `setlocale(LC_ALL, "")` first, like `initialize_main`.
pub fn lc_messages_is_en() -> bool {
    // SAFETY: setlocale with valid category and ""/NULL pointers is
    // always safe; the returned pointer is a static C string.
    unsafe {
        libc::setlocale(libc::LC_ALL, c"".as_ptr());
        let p = libc::setlocale(libc::LC_MESSAGES, std::ptr::null());
        if p.is_null() {
            return false;
        }
        std::ffi::CStr::from_ptr(p).to_bytes().starts_with(b"en_")
    }
}

use std::ffi::CStr;
#[cfg(unix)]
#[allow(dead_code)]
fn errno() -> i32 {
    // SAFETY: __errno_location is always available on Linux/glibc.
    unsafe { *libc::__errno_location() }
}

/// strerror(3) text for `errno`, matching error(3) output.
pub fn errno_str(e: i32) -> Vec<u8> {
    // SAFETY: strerror returns a pointer to a static C string.
    unsafe {
        let p = libc::strerror(e);
        if p.is_null() {
            Vec::new()
        } else {
            CStr::from_ptr(p).to_bytes().to_vec()
        }
    }
}

#[allow(dead_code)]
fn c_str(bytes: &[u8]) -> std::ffi::CString {
    std::ffi::CString::new(bytes).expect("argv strings cannot contain NUL")
}

/// Copy a possibly-null C string into owned bytes.
#[allow(dead_code)]
unsafe fn cstr_bytes(p: *const libc::c_char) -> Option<Vec<u8>> {
    if p.is_null() {
        None
    } else {
        Some(CStr::from_ptr(p).to_bytes().to_vec())
    }
}

// ==================================================================
// touch.c support — posixver, posixtime, parse_datetime subset,
// and the touch() per-file engine.
// ==================================================================

use std::env;
use std::ffi::CString;

// ------------------------------------------------------------------
// posixver.c — _POSIX2_VERSION conformance level.
// ------------------------------------------------------------------

/// glibc's compile-time `_POSIX2_VERSION` (unistd.h).
const DEFAULT_POSIX2_VERSION: i64 = 200809;

/// Port of gnulib posix2_version(): env `_POSIX2_VERSION` via strtol,
/// clamped to int range.
pub fn posix2_version() -> i64 {
    let v = match env::var("_POSIX2_VERSION") {
        Ok(s) if !s.is_empty() => strtol_full(&s).unwrap_or(DEFAULT_POSIX2_VERSION),
        _ => DEFAULT_POSIX2_VERSION,
    };
    v.clamp(i64::from(i32::MIN), i64::from(i32::MAX))
}

/// strtol(3) base-10 semantics: leading isspace, optional sign, digits;
/// the whole string must be consumed for the value to be used.
fn strtol_full(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r') {
        i += 1;
    }
    let mut neg = false;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        neg = b[i] == b'-';
        i += 1;
    }
    let start = i;
    let mut v: i64 = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        v = v.saturating_mul(10).saturating_add((b[i] - b'0') as i64);
        i += 1;
    }
    if i == start || i != b.len() {
        return None;
    }
    Some(if neg { -v } else { v })
}

// ------------------------------------------------------------------
// posixtm.c — POSIX [[CC]YY]MMDDhhmm[.ss] / MMDDhhmm[YY] parsing.
// ------------------------------------------------------------------

pub const PDS_TRAILING_YEAR: u32 = 1;
pub const PDS_CENTURY: u32 = 2;
pub const PDS_SECONDS: u32 = 4;
pub const PDS_PRE_2000: u32 = 8;
/// PDS_LEADING_YEAR is 0 (leading year is the default).
pub const PDS_LEADING_YEAR: u32 = 0;

#[derive(Clone, Copy, Default)]
struct Tm0 {
    sec: i32,
    min: i32,
    hour: i32,
    mday: i32,
    mon: i32,
    year: i32,
}

/// Port of posixtm.c year().
fn posix_year(tm: &mut Tm0, digit_pair: &[i32], n: usize, bits: u32) -> bool {
    match n {
        1 => {
            tm.year = digit_pair[0];
            if digit_pair[0] <= 68 {
                if bits & PDS_PRE_2000 != 0 {
                    return false;
                }
                tm.year += 100;
            }
        }
        2 => {
            if bits & PDS_CENTURY == 0 {
                return false;
            }
            tm.year = digit_pair[0] * 100 + digit_pair[1] - 1900;
        }
        0 => {
            // Current year (local time).
            let now = unsafe { libc::time(std::ptr::null_mut()) };
            let mut lt = std::mem::MaybeUninit::<libc::tm>::uninit();
            // SAFETY: localtime_r writes a full struct tm.
            let p = unsafe { libc::localtime_r(&now, lt.as_mut_ptr()) };
            if p.is_null() {
                return false;
            }
            // SAFETY: localtime_r succeeded, lt is initialized.
            tm.year = unsafe { lt.assume_init() }.tm_year;
        }
        _ => return false,
    }
    true
}

/// Port of posixtm.c posix_time_parse().
fn posix_time_parse(s: &[u8], bits: u32) -> Option<Tm0> {
    let mut tm = Tm0::default();
    let s_len = s.len();
    let mut len = s_len;
    let mut dot: Option<usize> = None;

    if bits & PDS_SECONDS != 0 {
        if let Some(d) = s.iter().position(|&c| c == b'.') {
            dot = Some(d);
            len = d;
            if s_len - len != 3 {
                return None;
            }
        }
    }

    if !(8..=12).contains(&len) || len % 2 != 0 {
        return None;
    }
    if !s[..len].iter().all(|c| c.is_ascii_digit()) {
        return None;
    }

    len /= 2;
    let mut pair = [0i32; 6];
    for i in 0..len {
        pair[i] = 10 * (s[2 * i] - b'0') as i32 + (s[2 * i + 1] - b'0') as i32;
    }

    let mut p = 0usize;
    let mut n = len;
    if bits & PDS_TRAILING_YEAR == 0 {
        let ny = n - 4;
        if !posix_year(&mut tm, &pair[..n], ny, bits) {
            return None;
        }
        p += ny;
        n = 4;
    }

    // MMDDhhmm
    tm.mon = pair[p] - 1;
    p += 1;
    tm.mday = pair[p];
    p += 1;
    tm.hour = pair[p];
    p += 1;
    tm.min = pair[p];
    p += 1;
    n -= 4;

    if bits & PDS_TRAILING_YEAR != 0 && !posix_year(&mut tm, &pair[p..], n, bits) {
        return None;
    }

    match dot {
        None => tm.sec = 0,
        Some(d) => {
            if s[d + 1].is_ascii_digit() && s[d + 2].is_ascii_digit() {
                tm.sec = 10 * (s[d + 1] - b'0') as i32 + (s[d + 2] - b'0') as i32;
            } else {
                return None;
            }
        }
    }
    Some(tm)
}

/// mktime(3) wrapper returning (epoch, normalized fields, isdst used).
/// Fails when glibc leaves tm_wday < 0 (gnulib's failure signal).
fn mktime_fields_isdst(f: &Tm0, isdst: i32) -> Option<(i64, Tm0)> {
    let mut tm = libc::tm {
        tm_sec: f.sec,
        tm_min: f.min,
        tm_hour: f.hour,
        tm_mday: f.mday,
        tm_mon: f.mon,
        tm_year: f.year,
        tm_wday: -1,
        tm_yday: 0,
        tm_isdst: isdst,
        tm_gmtoff: 0,
        tm_zone: std::ptr::null_mut(),
    };
    // SAFETY: tm is a valid, fully-initialized libc::tm.
    let t = unsafe { libc::mktime(&mut tm) };
    if tm.tm_wday < 0 {
        return None;
    }
    Some((
        t as i64,
        Tm0 {
            sec: tm.tm_sec,
            min: tm.tm_min,
            hour: tm.tm_hour,
            mday: tm.tm_mday,
            mon: tm.tm_mon,
            year: tm.tm_year,
        },
    ))
}

fn mktime_fields(f: &Tm0) -> Option<(i64, Tm0)> {
    mktime_fields_isdst(f, -1)
}

/// Port of posixtm.c posixtime(): POSIX date -> epoch seconds.
pub fn posixtime(s: &[u8], bits: u32) -> Option<i64> {
    let mut tm0 = posix_time_parse(s, bits)?;
    let mut leapsec = false;
    loop {
        let (t, tm1) = mktime_fields(&tm0)?;
        if tm0.year == tm1.year
            && tm0.mon == tm1.mon
            && tm0.mday == tm1.mday
            && tm0.hour == tm1.hour
            && tm0.min == tm1.min
            && tm0.sec == tm1.sec
        {
            return t.checked_add(if leapsec { 1 } else { 0 });
        }
        if tm0.sec != 60 {
            return None;
        }
        tm0.sec = 59;
        leapsec = true;
    }
}

// ------------------------------------------------------------------
// parse-datetime.y subset — absolute dates/times, zones, meridians,
// day shifts, weekdays, and simple relatives.
// ------------------------------------------------------------------

const BILLION: i64 = 1_000_000_000;
const MER24: i64 = 0;
const MERAM: i64 = 1;
const MERPM: i64 = 2;
const HOUR: i64 = 3600;

#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct Ts {
    pub sec: i64,
    pub nsec: i64,
}

#[derive(Clone, Copy)]
struct TextInt {
    neg: bool,
    val: i64, // pre-signed like gnulib textint.value
    digits: usize,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Tk {
    End,
    Num {
        signed: bool,
        neg: bool,
        val: i64,
        digits: usize,
    },
    Dec {
        signed: bool,
        neg: bool,
        sec: i64,
        nsec: i64,
    },
    Word(Word),
    At,
    Colon,
    Slash,
    Comma,
    Jtem,
    Ttem,
    Other(u8),
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Word {
    Month(i64),
    Wday(i64),
    Zone(i64, bool), // tZONE secs / tDAYZONE (adds 3600)
    LocalZone(i32),  // tLOCAL_ZONE — value is tm_isdst (-1/0/1)
    Dst,
    Unit(UnitKind, i64),
    Ordinal(i64),
    Ago,
    Hence,
    DayShift(i64),
    Meridian(i64),
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum UnitKind {
    Year,
    Month,
    Day,
    Hour,
    Minute,
    Second,
}

/// month_and_day_table lookup (uppercased input).
fn month_and_day_word(w: &[u8]) -> Option<Word> {
    const MONTHS: &[(&[u8], i64)] = &[
        (b"JANUARY", 1),
        (b"FEBRUARY", 2),
        (b"MARCH", 3),
        (b"APRIL", 4),
        (b"MAY", 5),
        (b"JUNE", 6),
        (b"JULY", 7),
        (b"AUGUST", 8),
        (b"SEPTEMBER", 9),
        (b"SEPT", 9),
        (b"OCTOBER", 10),
        (b"NOVEMBER", 11),
        (b"DECEMBER", 12),
    ];
    const WDAYS: &[(&[u8], i64)] = &[
        (b"SUNDAY", 0),
        (b"MONDAY", 1),
        (b"TUESDAY", 2),
        (b"TUES", 2),
        (b"WEDNESDAY", 3),
        (b"WEDNES", 3),
        (b"THURSDAY", 4),
        (b"THUR", 4),
        (b"THURS", 4),
        (b"FRIDAY", 5),
        (b"SATURDAY", 6),
    ];
    let abbrev = w.len() == 3 || (w.len() == 4 && w[3] == b'.');
    let hit = |name: &[u8]| -> bool {
        if abbrev {
            w.len() >= 3 && name.len() >= 3 && w[..3] == name[..3]
        } else {
            w == name
        }
    };
    for (name, m) in MONTHS {
        if hit(name) {
            return Some(Word::Month(*m));
        }
    }
    for (name, d) in WDAYS {
        if hit(name) {
            return Some(Word::Wday(*d));
        }
    }
    None
}

/// universal_time_zone_table — checked before local zones.
fn universal_zone_word(w: &[u8]) -> Option<Word> {
    match w {
        b"GMT" | b"UT" | b"UTC" => Some(Word::Zone(0, false)),
        _ => None,
    }
}

/// Fixed-offset zone tables (tZONE / tDAYZONE entries of
/// time_zone_table).  Local-zone names are checked between the
/// universal and this table, like gnulib's lookup_zone.
fn fixed_zone_word(w: &[u8]) -> Option<Word> {
    const ZONES: &[(&[u8], i64, bool)] = &[
        (b"WET", 0, false),
        (b"WEST", 0, true),
        (b"BST", 0, true),
        (b"ART", -3 * HOUR, false),
        (b"BRT", -3 * HOUR, false),
        (b"BRST", -3 * HOUR, true),
        (b"NST", -(3 * HOUR + 30 * 60), false),
        (b"NDT", -(3 * HOUR + 30 * 60), true),
        (b"AST", -4 * HOUR, false),
        (b"ADT", -4 * HOUR, true),
        (b"CLT", -4 * HOUR, false),
        (b"CLST", -4 * HOUR, true),
        (b"EST", -5 * HOUR, false),
        (b"EDT", -5 * HOUR, true),
        (b"CST", -6 * HOUR, false),
        (b"CDT", -6 * HOUR, true),
        (b"MST", -7 * HOUR, false),
        (b"MDT", -7 * HOUR, true),
        (b"PST", -8 * HOUR, false),
        (b"PDT", -8 * HOUR, true),
        (b"AKST", -9 * HOUR, false),
        (b"AKDT", -9 * HOUR, true),
        (b"HST", -10 * HOUR, false),
        (b"HAST", -10 * HOUR, false),
        (b"HADT", -10 * HOUR, true),
        (b"SST", -12 * HOUR, false),
        (b"WAT", HOUR, false),
        (b"CET", HOUR, false),
        (b"CEST", HOUR, true),
        (b"MET", HOUR, false),
        (b"MEZ", HOUR, false),
        (b"MEST", HOUR, true),
        (b"MESZ", HOUR, true),
        (b"EET", 2 * HOUR, false),
        (b"EEST", 2 * HOUR, true),
        (b"CAT", 2 * HOUR, false),
        (b"SAST", 2 * HOUR, false),
        (b"EAT", 3 * HOUR, false),
        (b"MSK", 3 * HOUR, false),
        (b"MSD", 3 * HOUR, true),
        (b"IST", 5 * HOUR + 30 * 60, false),
        (b"SGT", 8 * HOUR, false),
        (b"KST", 9 * HOUR, false),
        (b"JST", 9 * HOUR, false),
        (b"GST", 10 * HOUR, false),
        (b"NZST", 12 * HOUR, false),
        (b"NZDT", 12 * HOUR, true),
    ];
    for (name, val, dst) in ZONES {
        if w == *name {
            return Some(Word::Zone(*val, *dst));
        }
    }
    None
}

/// time_units_table (+ one trailing-'S' plural retry, C order).
fn unit_word(w: &[u8]) -> Option<Word> {
    const UNITS: &[(&[u8], UnitKind, i64)] = &[
        (b"YEAR", UnitKind::Year, 1),
        (b"MONTH", UnitKind::Month, 1),
        (b"FORTNIGHT", UnitKind::Day, 14),
        (b"WEEK", UnitKind::Day, 7),
        (b"DAY", UnitKind::Day, 1),
        (b"HOUR", UnitKind::Hour, 1),
        (b"MINUTE", UnitKind::Minute, 1),
        (b"MIN", UnitKind::Minute, 1),
        (b"SECOND", UnitKind::Second, 1),
        (b"SEC", UnitKind::Second, 1),
    ];
    for (name, k, m) in UNITS {
        if w == *name {
            return Some(Word::Unit(*k, *m));
        }
    }
    if w.len() > 1 && w.last() == Some(&b'S') {
        let stripped = &w[..w.len() - 1];
        for (name, k, m) in UNITS {
            if stripped == *name {
                return Some(Word::Unit(*k, *m));
            }
        }
    }
    None
}

fn relative_word(w: &[u8]) -> Option<Word> {
    const REL: &[(&[u8], Word)] = &[
        (b"TOMORROW", Word::DayShift(1)),
        (b"YESTERDAY", Word::DayShift(-1)),
        (b"TODAY", Word::DayShift(0)),
        (b"NOW", Word::DayShift(0)),
        (b"LAST", Word::Ordinal(-1)),
        (b"THIS", Word::Ordinal(0)),
        (b"NEXT", Word::Ordinal(1)),
        (b"FIRST", Word::Ordinal(1)),
        (b"THIRD", Word::Ordinal(3)),
        (b"FOURTH", Word::Ordinal(4)),
        (b"FIFTH", Word::Ordinal(5)),
        (b"SIXTH", Word::Ordinal(6)),
        (b"SEVENTH", Word::Ordinal(7)),
        (b"EIGHTH", Word::Ordinal(8)),
        (b"NINTH", Word::Ordinal(9)),
        (b"TENTH", Word::Ordinal(10)),
        (b"ELEVENTH", Word::Ordinal(11)),
        (b"TWELFTH", Word::Ordinal(12)),
        (b"AGO", Word::Ago),
        (b"HENCE", Word::Hence),
    ];
    for (name, tok) in REL {
        if w == *name {
            return Some(*tok);
        }
    }
    None
}

fn military_word(w: &[u8]) -> Option<Tk> {
    if w.len() != 1 {
        return None;
    }
    let c = w[0].to_ascii_uppercase();
    match c {
        b'A'..=b'I' => Some(Tk::Word(Word::Zone(HOUR * i64::from(c - b'A' + 1), false))),
        b'J' => Some(Tk::Jtem),
        b'K'..=b'M' => Some(Tk::Word(Word::Zone(HOUR * i64::from(c - b'K' + 10), false))),
        b'T' => Some(Tk::Ttem),
        b'N'..=b'Y' => Some(Tk::Word(Word::Zone(-HOUR * i64::from(c - b'N' + 1), false))),
        b'Z' => Some(Tk::Word(Word::Zone(0, false))),
        _ => None,
    }
}

/// lookup_zone port: universal table, then local-zone table, then
/// the fixed time_zone_table.
fn lookup_zone(w: &[u8], lz: &[Option<(Vec<u8>, i32)>; 2]) -> Option<Word> {
    if let Some(z) = universal_zone_word(w) {
        return Some(z);
    }
    for e in lz.iter().flatten() {
        if e.0 == w {
            return Some(Word::LocalZone(e.1));
        }
    }
    fixed_zone_word(w)
}

/// lookup_word port.
fn lookup_word(raw: &[u8], lz: &[Option<(Vec<u8>, i32)>; 2]) -> Option<Tk> {
    let mut up = [0u8; 64];
    if raw.is_empty() || raw.len() > up.len() {
        return None;
    }
    for (i, &c) in raw.iter().enumerate() {
        up[i] = c.to_ascii_uppercase();
    }
    let w = &up[..raw.len()];

    match w {
        b"AM" | b"A.M." => return Some(Tk::Word(Word::Meridian(MERAM))),
        b"PM" | b"P.M." => return Some(Tk::Word(Word::Meridian(MERPM))),
        _ => {}
    }
    if let Some(m) = month_and_day_word(w) {
        return Some(Tk::Word(m));
    }
    if let Some(z) = lookup_zone(w, lz) {
        return Some(Tk::Word(z));
    }
    if w == b"DST" {
        return Some(Tk::Word(Word::Dst));
    }
    if let Some(u) = unit_word(w) {
        return Some(Tk::Word(u));
    }
    if let Some(r) = relative_word(w) {
        return Some(Tk::Word(r));
    }
    if let Some(m) = military_word(w) {
        return Some(m);
    }
    if w.contains(&b'.') {
        let stripped: Vec<u8> = w.iter().copied().filter(|&c| c != b'.').collect();
        if let Some(z) = lookup_zone(&stripped, lz) {
            return Some(Tk::Word(z));
        }
    }
    None
}

fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// Result of lexing: tokens with the input offset just past each,
/// plus an optional lexer failure (a '?' token in the grammar —
/// unknown word or numeric overflow).  `fail.0` is the input offset
/// where parsing stopped (pc.input), `fail.1` the uppercased word
/// for the "unknown word" diagnostic when applicable.
struct Lexed {
    toks: Vec<Tk>,
    ends: Vec<usize>,
    fail: Option<(usize, Option<Vec<u8>>)>,
}

/// yylex port.
fn lex(s: &[u8], lz: &[Option<(Vec<u8>, i32)>; 2]) -> Lexed {
    let mut toks = Vec::new();
    let mut ends = Vec::new();
    let mut fail = None;
    let mut i = 0usize;
    let n = s.len();
    'lex: while i < n {
        let c = s[i];
        if is_space(c) {
            i += 1;
            continue;
        }
        if c.is_ascii_digit() || c == b'-' || c == b'+' {
            let mut p = i;
            let mut sign: i64 = 0;
            if c == b'-' || c == b'+' {
                sign = if c == b'-' { -1 } else { 1 };
                p += 1;
                while p < n && is_space(s[p]) {
                    p += 1;
                }
                if p >= n || !s[p].is_ascii_digit() {
                    // Lone sign — skip it and any spaces (yylex
                    // "skip the '-' sign" leaves input at p).
                    i = p;
                    continue;
                }
            }
            let num_start = p;
            // gnulib accumulates the sign during the digit loop, so
            // value is pre-signed (INT64_MIN literal parses).
            let mut val: i64 = 0;
            let mut overflow = false;
            while p < n && s[p].is_ascii_digit() {
                let d = i64::from(s[p] - b'0');
                let step = val.checked_mul(10).and_then(|v| {
                    if sign < 0 {
                        v.checked_sub(d)
                    } else {
                        v.checked_add(d)
                    }
                });
                match step {
                    Some(v) => val = v,
                    None => {
                        overflow = true;
                        break;
                    }
                }
                p += 1;
            }
            if overflow {
                // '?' token: pc.input stays at the first digit.
                fail = Some((num_start, None));
                break 'lex;
            }
            // digits counts only the digits themselves: pc->input
            // sits on the first digit (sign and spaces excluded),
            // like textint.digits = p - pc->input.
            let digits = p - num_start;
            if p < n && (s[p] == b'.' || s[p] == b',') && p + 1 < n && s[p + 1].is_ascii_digit() {
                p += 1;
                let mut ns: i64 = i64::from(s[p] - b'0');
                p += 1;
                for _ in 2..=9 {
                    ns *= 10;
                    if p < n && s[p].is_ascii_digit() {
                        ns += i64::from(s[p] - b'0');
                        p += 1;
                    }
                }
                if sign < 0 {
                    // Skip excess digits, bumping ns on first nonzero
                    // (truncate toward -inf).
                    let mut q = p;
                    while q < n && s[q].is_ascii_digit() {
                        if s[q] != b'0' {
                            ns += 1;
                            break;
                        }
                        q += 1;
                    }
                }
                while p < n && s[p].is_ascii_digit() {
                    p += 1;
                }
                let (sec_v, ns_v) = if sign < 0 && ns != 0 {
                    match val.checked_sub(1) {
                        Some(v) => (v, BILLION - ns),
                        None => {
                            fail = Some((num_start, None));
                            break 'lex;
                        }
                    }
                } else {
                    (val, ns)
                };
                toks.push(Tk::Dec {
                    signed: sign != 0,
                    neg: sign < 0,
                    sec: sec_v,
                    nsec: ns_v,
                });
            } else {
                toks.push(Tk::Num {
                    signed: sign != 0,
                    neg: sign < 0,
                    val,
                    digits,
                });
            }
            ends.push(p);
            i = p;
            continue;
        }
        if c.is_ascii_alphabetic() {
            let start = i;
            while i < n && (s[i].is_ascii_alphabetic() || s[i] == b'.') {
                i += 1;
            }
            // gnulib's lexer buffer holds at most 19 chars + NUL.
            let word_end = i.min(start + 19);
            let word = &s[start..word_end];
            match lookup_word(word, lz) {
                Some(t) => {
                    toks.push(t);
                    ends.push(i);
                }
                None => {
                    // lookup_word leaves buff uppercased with all '.'
                    // stripped when it returns NULL.
                    let mut up: Vec<u8> = word
                        .iter()
                        .copied()
                        .map(|b| b.to_ascii_uppercase())
                        .filter(|&b| b != b'.')
                        .collect();
                    up.shrink_to_fit();
                    fail = Some((i, Some(up)));
                    break 'lex;
                }
            }
            continue;
        }
        i += 1;
        match c {
            b'@' => {
                toks.push(Tk::At);
                ends.push(i);
            }
            b':' => {
                toks.push(Tk::Colon);
                ends.push(i);
            }
            b'/' => {
                toks.push(Tk::Slash);
                ends.push(i);
            }
            b',' => {
                toks.push(Tk::Comma);
                ends.push(i);
            }
            b'(' => {
                // The '(' was already consumed; the C loop counts it,
                // so depth starts at 1.
                let mut depth = 1i32;
                let mut closed = false;
                while i < n {
                    let ch = s[i];
                    i += 1;
                    if ch == b'(' {
                        depth += 1;
                    } else if ch == b')' {
                        depth -= 1;
                        if depth == 0 {
                            closed = true;
                            break;
                        }
                    }
                }
                if !closed {
                    // Unterminated '(' — yylex returns EOF(0) here,
                    // i.e. normal end of input (not a '?' failure).
                    break 'lex;
                }
            }
            _ => {
                toks.push(Tk::Other(c));
                ends.push(i);
            }
        }
    }
    toks.push(Tk::End);
    ends.push(n);
    Lexed { toks, ends, fail }
}

// ------------------------------------------------------------------
// Parser state — pc fields seeded from base's local broken-down time.
// ------------------------------------------------------------------

#[derive(Clone, Copy, Default)]
struct Rel {
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    minutes: i64,
    seconds: i64,
    ns: i64,
}

struct Pc {
    year_val: i64,
    year_digits: usize,
    month: i64,
    day: i64,
    hour: i64,
    minutes: i64,
    sec: i64,
    nsec: i64,
    meridian: i64,
    base_isdst: i32,
    times_seen: u32,
    dates_seen: u32,
    days_seen: u32,
    rels_seen: u32,
    j_zones: u32,
    zones_seen: u32,
    time_zone: i64,
    day_ordinal: i64,
    day_number: i64,
    rel: Rel,
    timespec_seen: bool,
    timespec: Ts,
    year_seen: bool,
    local_zones_seen: u32,
    local_isdst: i32,
    dsts_seen: u32,
    // Local time zone abbreviations probed from the effective TZ
    // (up to two entries: standard and daylight).  Empty name = absent.
    lz: [Option<(Vec<u8>, i32)>; 2],
    // --debug transcript (bytes exactly as gnulib writes to stderr,
    // including the hardcoded "date: " herald).
    debug: bool,
    dbg: Vec<u8>,
    debug_dates_seen: bool,
    debug_days_seen: bool,
    debug_times_seen: bool,
    debug_local_zones_seen: bool,
    debug_zones_seen: bool,
    debug_year_seen: bool,
    debug_ordinal_day_seen: bool,
}

/// Which grammar item production matched — drives the --debug
/// "parsed X part:" line, mirroring the item: action labels.
#[derive(Clone, Copy, PartialEq)]
enum ItemKind {
    Datetime,
    Time,
    LocalZone,
    J,
    Zone,
    Date,
    Day,
    Relative,
    Number,
    Hybrid,
}

// ------------------------------------------------------------------
// --debug transcript helpers (parse-datetime.y dbg_* ports).  Every
// logical line gets exactly one hardcoded "date: " herald.
// ------------------------------------------------------------------

fn dbg_line(pc: &mut Pc, content: &[u8]) {
    if !pc.debug {
        return;
    }
    pc.dbg.extend_from_slice(b"date: ");
    pc.dbg.extend_from_slice(content);
}

fn dbg_fstr(pc: &mut Pc, s: &str) {
    dbg_line(pc, s.as_bytes());
}

/// str_days port: ordinal prefix + weekday name.
fn str_days(pc: &Pc) -> Vec<u8> {
    const ORDINALS: [&[u8]; 14] = [
        b"last",
        b"this",
        b"next/first",
        b"(SECOND)",
        b"third",
        b"fourth",
        b"fifth",
        b"sixth",
        b"seventh",
        b"eight",
        b"ninth",
        b"tenth",
        b"eleventh",
        b"twelfth",
    ];
    const DAYS: [&[u8]; 7] = [b"Sun", b"Mon", b"Tue", b"Wed", b"Thu", b"Fri", b"Sat"];
    let mut buf = Vec::new();
    if pc.debug_ordinal_day_seen {
        if (-1..=12).contains(&pc.day_ordinal) {
            buf.extend_from_slice(ORDINALS[(pc.day_ordinal + 1) as usize]);
        } else {
            buf.extend_from_slice(format!("{}", pc.day_ordinal).as_bytes());
        }
    }
    if (0..=6).contains(&pc.day_number) {
        if !buf.is_empty() {
            buf.push(b' ');
        }
        buf.extend_from_slice(DAYS[pc.day_number as usize]);
    }
    buf
}

/// time_zone_str port: +HH[:MM[:SS]] / -HH[:MM[:SS]].
fn time_zone_str(tz: i64) -> Vec<u8> {
    let sign = if tz < 0 { b'-' } else { b'+' };
    let hour = (tz / 3600).abs();
    let off = (tz % 3600).abs();
    let mut s = format!("{}{:02}", sign as char, hour).into_bytes();
    if off != 0 {
        let mm = off / 60;
        let ss = off % 60;
        s.extend_from_slice(format!(":{:02}", mm).as_bytes());
        if ss != 0 {
            s.extend_from_slice(format!(":{:02}", ss).as_bytes());
        }
    }
    s
}

/// tm_year_str port: year-minus-1900 rendered without overflow.
fn tm_year_str(tm_year: i32) -> Vec<u8> {
    let a = (tm_year / 100 + 19).abs();
    let b = (tm_year % 100).abs();
    if tm_year >= -1900 {
        format!("{:02}{:02}", a, b).into_bytes()
    } else {
        format!("-{:02}{:02}", a, b).into_bytes()
    }
}

/// strftime(3) into bytes for the fixed debug formats.
fn strftime_bytes(fmt: &[u8], tm: &libc::tm) -> Vec<u8> {
    let mut buf = [0u8; 256];
    // SAFETY: buf is writable; fmt is NUL-terminated; tm valid.
    let n = unsafe {
        libc::strftime(
            buf.as_mut_ptr() as *mut libc::c_char,
            buf.len(),
            fmt.as_ptr() as *const libc::c_char,
            tm,
        )
    };
    if n == 0 {
        Vec::new()
    } else {
        buf[..n].to_vec()
    }
}

/// debug_strftime port: "%02d:%02d:%02d".
fn debug_strftime(h: i64, m: i64, s: i64) -> Vec<u8> {
    format!("{:02}:{:02}:{:02}", h, m, s).into_bytes()
}

/// debug_strfdate port: "(Y-M-D) YYYY-MM-DD" (year via tm_year_str).
fn debug_strfdate(tm_year: i32, mon: i32, mday: i32) -> Vec<u8> {
    let mut v = b"(Y-M-D) ".to_vec();
    v.extend_from_slice(&tm_year_str(tm_year));
    v.extend_from_slice(format!("-{:02}-{:02}", mon + 1, mday).as_bytes());
    v
}

/// debug_strfdatetime port: "(Y-M-D) YYYY-MM-DD HH:MM:SS" via
/// strftime(3), plus " TZ=±HH:MM[:SS]" when pc.zones_seen.
fn debug_strfdatetime(pc: Option<&Pc>, tm: &libc::tm) -> Vec<u8> {
    let mut v = strftime_bytes(b"(Y-M-D) %Y-%m-%d %H:%M:%S\0", tm);
    if let Some(pc) = pc {
        if pc.zones_seen != 0 {
            v.extend_from_slice(b" TZ=");
            v.extend_from_slice(&time_zone_str(pc.time_zone));
        }
    }
    v
}

/// debug_print_current_time port.
fn debug_print_current_time(pc: &mut Pc, item: &str) {
    if !pc.debug {
        return;
    }
    let mut line = format!("parsed {} part: ", item).into_bytes();
    let mut space = false;

    if pc.dates_seen != 0 && !pc.debug_dates_seen {
        line.extend_from_slice(
            format!("(Y-M-D) {:04}-{:02}-{:02}", pc.year_val, pc.month, pc.day).as_bytes(),
        );
        pc.debug_dates_seen = true;
        space = true;
    }
    if pc.year_seen != pc.debug_year_seen {
        if space {
            line.push(b' ');
        }
        line.extend_from_slice(format!("year: {:04}", pc.year_val).as_bytes());
        pc.debug_year_seen = pc.year_seen;
        space = true;
    }
    if pc.times_seen != 0 && !pc.debug_times_seen {
        if space {
            line.push(b' ');
        }
        line.extend_from_slice(
            format!("{:02}:{:02}:{:02}", pc.hour, pc.minutes, pc.sec).as_bytes(),
        );
        if pc.nsec != 0 {
            line.extend_from_slice(format!(".{:09}", pc.nsec).as_bytes());
        }
        if pc.meridian == MERPM {
            line.extend_from_slice(b"pm");
        }
        pc.debug_times_seen = true;
        space = true;
    }
    if pc.days_seen != 0 && !pc.debug_days_seen {
        if space {
            line.push(b' ');
        }
        line.extend_from_slice(
            format!(
                "{} (day ordinal={} number={})",
                String::from_utf8_lossy(&str_days(pc)),
                pc.day_ordinal,
                pc.day_number
            )
            .as_bytes(),
        );
        pc.debug_days_seen = true;
        space = true;
    }
    if pc.local_zones_seen != 0 && !pc.debug_local_zones_seen {
        if space {
            line.push(b' ');
        }
        line.extend_from_slice(
            format!(
                "isdst={}{}",
                pc.local_isdst,
                if pc.dsts_seen != 0 { " DST" } else { "" }
            )
            .as_bytes(),
        );
        pc.debug_local_zones_seen = true;
        space = true;
    }
    if pc.zones_seen != 0 && !pc.debug_zones_seen {
        if space {
            line.push(b' ');
        }
        line.extend_from_slice(b"UTC");
        line.extend_from_slice(&time_zone_str(pc.time_zone));
        pc.debug_zones_seen = true;
        space = true;
    }
    if pc.timespec_seen {
        if space {
            line.push(b' ');
        }
        line.extend_from_slice(format!("number of seconds: {}", pc.timespec.sec).as_bytes());
    }
    line.push(b'\n');
    dbg_line(pc, &line);
}

/// print_rel_part port.
fn print_rel_part(line: &mut Vec<u8>, space: &mut bool, val: i64, name: &str) {
    if val == 0 {
        return;
    }
    if *space {
        line.push(b' ');
    }
    line.extend_from_slice(format!("{:+} {}", val, name).as_bytes());
    *space = true;
}

/// debug_print_relative_time port.
fn debug_print_relative_time(pc: &mut Pc, item: &str) {
    if !pc.debug {
        return;
    }
    let mut line = format!("parsed {} part: ", item).into_bytes();
    let r = pc.rel;
    if r.year == 0
        && r.month == 0
        && r.day == 0
        && r.hour == 0
        && r.minutes == 0
        && r.seconds == 0
        && r.ns == 0
    {
        line.extend_from_slice(b"today/this/now\n");
        dbg_line(pc, &line);
        return;
    }
    let mut space = false;
    print_rel_part(&mut line, &mut space, r.year, "year(s)");
    print_rel_part(&mut line, &mut space, r.month, "month(s)");
    print_rel_part(&mut line, &mut space, r.day, "day(s)");
    print_rel_part(&mut line, &mut space, r.hour, "hour(s)");
    print_rel_part(&mut line, &mut space, r.minutes, "minutes");
    print_rel_part(&mut line, &mut space, r.seconds, "seconds");
    print_rel_part(&mut line, &mut space, r.ns, "nanoseconds");
    line.push(b'\n');
    dbg_line(pc, &line);
}

struct Parser<'a> {
    toks: &'a [Tk],
    pos: usize,
    pc: Pc,
    /// parse_items consumed every token (reached End).
    completed: bool,
    /// Debug-buffer offset where the last item's block starts.
    last_mark: usize,
    /// Whether the last item's tail reduction consulted lookahead.
    last_defer: bool,
    /// How the failing item attempt ended: a plain syntax error
    /// (lookahead had no action — pc->input past the lookahead), an
    /// action YYABORT after a default-reduction chain (pc->input
    /// past the last shifted token), or an action YYABORT where a
    /// non-default reduction had already fetched lookahead
    /// (pc->input past that lookahead).
    fail_kind: FailKind,
}

#[derive(Clone, Copy, PartialEq)]
enum FailKind {
    None,
    AbortNoFetch,
    AbortFetch,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Tk {
        self.toks[self.pos.min(self.toks.len() - 1)]
    }
    fn bump(&mut self) -> Tk {
        let t = self.peek();
        if self.pos < self.toks.len() - 1 {
            self.pos += 1;
        }
        t
    }
    fn eat(&mut self, t: Tk) -> bool {
        if self.peek() == t {
            self.bump();
            true
        } else {
            false
        }
    }
    fn at(&self, off: usize) -> Tk {
        self.toks[(self.pos + off).min(self.toks.len() - 1)]
    }

    fn num_ti(&self) -> Option<TextInt> {
        match self.peek() {
            Tk::Num {
                neg, val, digits, ..
            } => Some(TextInt { neg, val, digits }),
            _ => None,
        }
    }

    /// checked_* wrapper for YYABORT-equivalent failures: records
    /// how the C parser's pc->input should be computed on parse_fail.
    fn ck_k<T>(&mut self, r: Option<T>, k: FailKind) -> Option<T> {
        match r {
            Some(v) => Some(v),
            None => {
                self.fail_kind = k;
                None
            }
        }
    }

    // ---- grammar productions ----

    /// seconds := signed_seconds | unsigned_seconds
    fn seconds(&mut self) -> Option<Ts> {
        match self.peek() {
            Tk::Dec { sec, nsec, .. } => {
                self.bump();
                Some(Ts { sec, nsec })
            }
            Tk::Num { val, .. } => {
                self.bump();
                Some(Ts { sec: val, nsec: 0 })
            }
            _ => None,
        }
    }

    /// time_zone_hhmm: compute zone offset (seconds) from signed
    /// number + optional :minutes.  Does NOT touch zones_seen
    /// (only the zone_offset *production* increments it).
    fn hhmm_zone(&mut self) -> Option<i64> {
        let s = match self.peek() {
            Tk::Num {
                signed: true,
                neg,
                val,
                digits,
            } => TextInt { neg, val, digits },
            _ => return None,
        };
        self.bump();
        // An explicit ':mm' means o_colon_minutes reduced via the
        // ':' tUNUMBER production — a default-reduction chain to the
        // time_zone_hhmm action, so no lookahead is fetched on abort.
        // The empty o_colon_minutes case fetched lookahead to decide.
        let kind = if matches!(self.peek(), Tk::Colon) {
            FailKind::AbortNoFetch
        } else {
            FailKind::AbortFetch
        };
        let mut mm: i64 = -1;
        if self.eat(Tk::Colon) {
            match self.peek() {
                Tk::Num {
                    signed: false, val, ..
                } => {
                    mm = val;
                    self.bump();
                }
                _ => return None,
            }
        }
        let mut sv = s.val;
        if (s.digits as i64) <= 2 && mm < 0 {
            sv = self.ck_k(sv.checked_mul(100), kind)?;
        }
        let n_minutes = if mm < 0 {
            sv / 100 * 60 + sv % 100
        } else {
            let base = self.ck_k(sv.checked_mul(60), kind)?;
            if s.neg {
                self.ck_k(base.checked_sub(mm), kind)?
            } else {
                self.ck_k(base.checked_add(mm), kind)?
            }
        };
        if !(-24 * 60..=24 * 60).contains(&n_minutes) {
            self.fail_kind = kind;
            return None;
        }
        Some(n_minutes * 60)
    }

    /// zone_offset := tSNUMBER o_colon_minutes (increments zones_seen).
    fn zone_offset(&mut self) -> Option<()> {
        let z = self.hhmm_zone()?;
        self.pc.time_zone = z;
        self.pc.zones_seen += 1;
        Some(())
    }

    fn o_zone_offset(&mut self) -> Option<()> {
        if matches!(self.peek(), Tk::Num { signed: true, .. }) {
            self.zone_offset()?;
        }
        Some(())
    }

    /// iso_8601_time productions.
    fn iso_8601_time(&mut self) -> Option<()> {
        let h = match self.peek() {
            Tk::Num {
                signed: false, val, ..
            } => {
                self.bump();
                val
            }
            _ => return None,
        };
        self.pc.hour = h;
        self.pc.minutes = 0;
        self.pc.sec = 0;
        self.pc.nsec = 0;
        self.pc.meridian = MER24;
        if self.eat(Tk::Colon) {
            match self.peek() {
                Tk::Num {
                    signed: false, val, ..
                } => {
                    self.bump();
                    self.pc.minutes = val;
                }
                _ => return None,
            }
            if self.eat(Tk::Colon) {
                match self.peek() {
                    Tk::Dec {
                        neg: false,
                        sec,
                        nsec,
                        ..
                    } => {
                        self.bump();
                        self.pc.sec = sec;
                        self.pc.nsec = nsec;
                    }
                    Tk::Num {
                        signed: false, val, ..
                    } => {
                        self.bump();
                        self.pc.sec = val;
                        self.pc.nsec = 0;
                    }
                    _ => return None,
                }
            }
            self.o_zone_offset()?;
        } else if matches!(self.peek(), Tk::Num { signed: true, .. }) {
            self.zone_offset()?;
        }
        Some(())
    }

    /// time item — meridian forms or iso_8601_time.
    /// Returns defer=true when the item's tail reduction consults
    /// lookahead (iso_8601_time's optional zone_offset), which in
    /// the C parser lets a pending '?' lex diagnostic print first.
    fn time_item(&mut self) -> Option<bool> {
        // Lookahead for meridian-terminated forms (absolute indices).
        let mut j = self.pos;
        let mut meridian_form = false;
        if matches!(self.toks.get(j), Some(Tk::Num { signed: false, .. })) {
            j += 1;
            match self.toks.get(j).copied().unwrap_or(Tk::End) {
                Tk::Word(Word::Meridian(_)) => meridian_form = true,
                Tk::Colon => {
                    j += 1;
                    if matches!(self.toks.get(j), Some(Tk::Num { signed: false, .. })) {
                        j += 1;
                        match self.toks.get(j).copied().unwrap_or(Tk::End) {
                            Tk::Word(Word::Meridian(_)) => meridian_form = true,
                            Tk::Colon => {
                                j += 1;
                                match self.toks.get(j).copied().unwrap_or(Tk::End) {
                                    Tk::Dec { neg: false, .. } | Tk::Num { signed: false, .. } => {
                                        j += 1;
                                        if matches!(
                                            self.toks.get(j),
                                            Some(Tk::Word(Word::Meridian(_)))
                                        ) {
                                            meridian_form = true;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        if meridian_form {
            let h = match self.peek() {
                Tk::Num {
                    signed: false, val, ..
                } => {
                    self.bump();
                    val
                }
                _ => return None,
            };
            self.pc.hour = h;
            self.pc.minutes = 0;
            self.pc.sec = 0;
            self.pc.nsec = 0;
            if self.eat(Tk::Colon) {
                match self.peek() {
                    Tk::Num {
                        signed: false, val, ..
                    } => {
                        self.bump();
                        self.pc.minutes = val;
                    }
                    _ => return None,
                }
                if self.eat(Tk::Colon) {
                    match self.peek() {
                        Tk::Dec {
                            neg: false,
                            sec,
                            nsec,
                            ..
                        } => {
                            self.bump();
                            self.pc.sec = sec;
                            self.pc.nsec = nsec;
                        }
                        Tk::Num {
                            signed: false, val, ..
                        } => {
                            self.bump();
                            self.pc.sec = val;
                            self.pc.nsec = 0;
                        }
                        _ => return None,
                    }
                }
            }
            match self.bump() {
                Tk::Word(Word::Meridian(m)) => self.pc.meridian = m,
                _ => return None,
            }
            self.pc.times_seen += 1;
            return Some(false);
        }
        self.iso_8601_time()?;
        self.pc.times_seen += 1;
        Some(true)
    }

    /// iso_8601_date := tUNUMBER tSNUMBER tSNUMBER.
    fn iso_8601_date(&mut self) -> Option<()> {
        let y = match self.peek() {
            Tk::Num {
                signed: false,
                val,
                digits,
                ..
            } => TextInt {
                neg: false,
                val,
                digits,
            },
            _ => return None,
        };
        self.bump();
        let m = match self.peek() {
            Tk::Num {
                signed: true,
                neg,
                val,
                digits,
            } => TextInt { neg, val, digits },
            _ => return None,
        };
        self.bump();
        let d = match self.peek() {
            Tk::Num {
                signed: true,
                neg,
                val,
                digits,
            } => TextInt { neg, val, digits },
            _ => return None,
        };
        self.bump();
        self.pc.year_val = y.val;
        self.pc.year_digits = y.digits;
        self.pc.month = self.ck_k(0i64.checked_sub(m.val), FailKind::AbortNoFetch)?;
        self.pc.day = self.ck_k(0i64.checked_sub(d.val), FailKind::AbortNoFetch)?;
        Some(())
    }

    /// iso_8601_datetime := iso_8601_date 'T' iso_8601_time.
    fn iso_8601_datetime(&mut self) -> Option<()> {
        self.iso_8601_date()?;
        if !matches!(self.peek(), Tk::Ttem) {
            return None;
        }
        self.bump();
        self.iso_8601_time()?;
        self.pc.times_seen += 1;
        self.pc.dates_seen += 1;
        Some(())
    }

    /// tUNUMBER tMONTH [tUNUMBER|tSNUMBER] — 'D Mon' / '17-JUN-1992'
    /// / 'D Mon YYYY'.  Returns defer=true for the two-component
    /// form (a year may still follow).
    fn date_num_month(&mut self) -> Option<bool> {
        let d = match self.peek() {
            Tk::Num {
                signed: false, val, ..
            } => val,
            _ => return None,
        };
        self.bump();
        let m = match self.bump() {
            Tk::Word(Word::Month(m)) => m,
            _ => return None,
        };
        self.pc.day = d;
        self.pc.month = m;
        match self.peek() {
            // tUNUMBER tMONTH tSNUMBER — year negated (17-JUN-1992).
            Tk::Num {
                signed: true,
                neg,
                val,
                digits,
            } => {
                let y = TextInt { neg, val, digits };
                self.bump();
                self.pc.year_val = self.ck_k(0i64.checked_sub(y.val), FailKind::AbortNoFetch)?;
                self.pc.year_digits = y.digits;
            }
            // tUNUMBER tMONTH tUNUMBER — plain year.
            Tk::Num {
                signed: false,
                val,
                digits,
                ..
            } => {
                self.bump();
                self.pc.year_val = val;
                self.pc.year_digits = digits;
            }
            _ => {
                self.pc.dates_seen += 1;
                return Some(true);
            }
        }
        self.pc.dates_seen += 1;
        Some(false)
    }

    /// Slash dates: UNUM '/' UNUM ['/' UNUM].  Returns defer=true
    /// for the two-component form (a third '/' component may follow).
    fn date_slash(&mut self) -> Option<bool> {
        let first = match self.peek() {
            Tk::Num {
                signed: false,
                val,
                digits,
                ..
            } => TextInt {
                neg: false,
                val,
                digits,
            },
            _ => return None,
        };
        self.bump();
        if !self.eat(Tk::Slash) {
            return None;
        }
        let second = match self.peek() {
            Tk::Num {
                signed: false, val, ..
            } => {
                self.bump();
                val
            }
            _ => return None,
        };
        if self.eat(Tk::Slash) {
            let third = match self.peek() {
                Tk::Num {
                    signed: false,
                    val,
                    digits,
                    ..
                } => {
                    self.bump();
                    TextInt {
                        neg: false,
                        val,
                        digits,
                    }
                }
                _ => return None,
            };
            if first.digits >= 4 {
                // YYYY/M/D
                if self.pc.debug {
                    let line = format!(
                        "warning: value {} has {} digits. Assuming YYYY/MM/DD\n",
                        first.val, first.digits
                    )
                    .into_bytes();
                    dbg_line(&mut self.pc, &line);
                }
                self.pc.year_val = first.val;
                self.pc.year_digits = first.digits;
                self.pc.month = second;
                self.pc.day = third.val;
            } else {
                // MM/DD/YY[YY]
                if self.pc.debug {
                    let line = format!(
                        "warning: value {} has less than 4 digits. Assuming MM/DD/YY[YY]\n",
                        first.val
                    )
                    .into_bytes();
                    dbg_line(&mut self.pc, &line);
                }
                self.pc.month = first.val;
                self.pc.day = second;
                self.pc.year_val = third.val;
                self.pc.year_digits = third.digits;
            }
        } else {
            self.pc.month = first.val;
            self.pc.day = second;
            self.pc.dates_seen += 1;
            return Some(true);
        }
        self.pc.dates_seen += 1;
        Some(false)
    }

    /// Month-name dates.  Returns defer=true when the tail can
    /// still accept ',' tUNUMBER (tMONTH tUNUMBER form).
    fn date_month(&mut self) -> Option<bool> {
        let m = match self.peek() {
            Tk::Word(Word::Month(m)) => m,
            _ => return None,
        };
        self.bump();
        match self.peek() {
            // tMONTH tUNUMBER [',' tUNUMBER]
            Tk::Num {
                signed: false,
                val: dv,
                ..
            } => {
                self.bump();
                self.pc.month = m;
                self.pc.day = dv;
                if self.eat(Tk::Comma) {
                    match self.peek() {
                        Tk::Num {
                            signed: false,
                            val: yv,
                            digits,
                            ..
                        } => {
                            self.bump();
                            self.pc.year_val = yv;
                            self.pc.year_digits = digits;
                        }
                        _ => return None,
                    }
                    self.pc.dates_seen += 1;
                    return Some(false);
                }
                self.pc.dates_seen += 1;
                Some(true)
            }
            // tMONTH tSNUMBER tSNUMBER (JUN-17-1992)
            Tk::Num { signed: true, .. } => {
                let d = match self.peek() {
                    Tk::Num {
                        signed: true,
                        neg,
                        val,
                        digits,
                    } => TextInt { neg, val, digits },
                    _ => return None,
                };
                self.bump();
                let y = match self.peek() {
                    Tk::Num {
                        signed: true,
                        neg,
                        val,
                        digits,
                    } => TextInt { neg, val, digits },
                    _ => return None,
                };
                self.bump();
                self.pc.month = m;
                self.pc.day = self.ck_k(0i64.checked_sub(d.val), FailKind::AbortNoFetch)?;
                self.pc.year_val = self.ck_k(0i64.checked_sub(y.val), FailKind::AbortNoFetch)?;
                self.pc.year_digits = y.digits;
                self.pc.dates_seen += 1;
                Some(false)
            }
            _ => None,
        }
    }

    /// day productions.  Returns defer=true for bare tDAY (a ','
    /// may still follow); the comma and ordinal/number forms are
    /// lookahead-free at the tail.
    fn day_item(&mut self) -> Option<bool> {
        match self.peek() {
            Tk::Word(Word::Wday(d)) => {
                self.bump();
                self.pc.day_number = d;
                self.pc.day_ordinal = 0;
                let defer = !self.eat(Tk::Comma);
                self.pc.days_seen += 1;
                Some(defer)
            }
            Tk::Word(Word::Ordinal(o)) => {
                if !matches!(self.at(1), Tk::Word(Word::Wday(_))) {
                    return None;
                }
                self.bump();
                match self.bump() {
                    Tk::Word(Word::Wday(d)) => {
                        self.pc.day_ordinal = o;
                        self.pc.day_number = d;
                        self.pc.debug_ordinal_day_seen = true;
                        self.pc.days_seen += 1;
                        Some(false)
                    }
                    _ => None,
                }
            }
            Tk::Num {
                signed: false, val, ..
            } if matches!(self.at(1), Tk::Word(Word::Wday(_))) => {
                self.bump();
                match self.bump() {
                    Tk::Word(Word::Wday(d)) => {
                        self.pc.day_ordinal = val;
                        self.pc.day_number = d;
                        self.pc.debug_ordinal_day_seen = true;
                        self.pc.days_seen += 1;
                        Some(false)
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// relunit_snumber inner: tSNUMBER <unit>.  The number is
    /// consumed before the unit check so a failure leaves pos at
    /// the lookahead token, like the C shift-then-decide parser.
    fn relsnum_unit(&mut self) -> Option<Rel> {
        let val = match self.peek() {
            Tk::Num {
                signed: true, val, ..
            } => val,
            _ => return None,
        };
        self.bump();
        match self.peek() {
            Tk::Word(Word::Unit(kind, mult)) => {
                self.bump();
                let v = val;
                let mut r = Rel::default();
                match kind {
                    UnitKind::Year => r.year = v,
                    UnitKind::Month => r.month = v,
                    UnitKind::Day => {
                        r.day = self.ck_k(v.checked_mul(mult), FailKind::AbortNoFetch)?
                    }
                    UnitKind::Hour => r.hour = v,
                    UnitKind::Minute => r.minutes = v,
                    UnitKind::Second => r.seconds = v,
                }
                Some(r)
            }
            _ => None,
        }
    }

    /// relunit productions.
    fn relunit(&mut self) -> Option<Rel> {
        match self.peek() {
            Tk::Word(Word::Ordinal(o)) => {
                self.bump();
                match self.peek() {
                    Tk::Word(Word::Unit(kind, mult)) => {
                        self.bump();
                        let mut r = Rel::default();
                        match kind {
                            UnitKind::Year => r.year = o,
                            UnitKind::Month => r.month = o,
                            UnitKind::Day => {
                                r.day = self.ck_k(o.checked_mul(mult), FailKind::AbortNoFetch)?
                            }
                            UnitKind::Hour => r.hour = o,
                            UnitKind::Minute => r.minutes = o,
                            UnitKind::Second => r.seconds = o,
                        }
                        Some(r)
                    }
                    _ => None,
                }
            }
            Tk::Num {
                signed: false, val, ..
            } => {
                self.bump();
                match self.peek() {
                    Tk::Word(Word::Unit(kind, mult)) => {
                        self.bump();
                        let mut r = Rel::default();
                        match kind {
                            UnitKind::Year => r.year = val,
                            UnitKind::Month => r.month = val,
                            UnitKind::Day => {
                                r.day = self.ck_k(val.checked_mul(mult), FailKind::AbortNoFetch)?
                            }
                            UnitKind::Hour => r.hour = val,
                            UnitKind::Minute => r.minutes = val,
                            UnitKind::Second => r.seconds = val,
                        }
                        Some(r)
                    }
                    _ => None,
                }
            }
            Tk::Num { signed: true, .. } => self.relsnum_unit(),
            Tk::Dec {
                signed: _,
                sec,
                nsec,
                ..
            } => {
                self.bump();
                match self.peek() {
                    Tk::Word(Word::Unit(UnitKind::Second, _)) => {
                        self.bump();
                        Some(Rel {
                            seconds: sec,
                            ns: nsec,
                            ..Rel::default()
                        })
                    }
                    _ => None,
                }
            }
            Tk::Word(Word::Unit(kind, mult)) => {
                self.bump();
                let mut r = Rel::default();
                match kind {
                    UnitKind::Year => r.year = 1,
                    UnitKind::Month => r.month = 1,
                    UnitKind::Day => r.day = mult,
                    UnitKind::Hour => r.hour = 1,
                    UnitKind::Minute => r.minutes = 1,
                    UnitKind::Second => r.seconds = 1,
                }
                Some(r)
            }
            _ => self.relsnum_unit(),
        }
    }

    /// rel := relunit [tAGO|tHENCE] | dayshift.
    /// Returns defer=true when no ago/hence followed (tAGO may
    /// still come); dayshift and ago/hence forms are tail-complete.
    fn rel_item(&mut self) -> Option<bool> {
        if let Tk::Word(Word::DayShift(d)) = self.peek() {
            self.bump();
            let r = Rel {
                day: d,
                ..Rel::default()
            };
            self.apply_rel(r, false)?;
            return Some(false);
        }
        let mut r = self.relunit()?;
        // relunit tAGO → apply factor -1 to THIS relunit only.
        match self.peek() {
            Tk::Word(Word::Ago) => {
                self.bump();
                r.year = self.ck_k(r.year.checked_neg(), FailKind::AbortNoFetch)?;
                r.month = self.ck_k(r.month.checked_neg(), FailKind::AbortNoFetch)?;
                r.day = self.ck_k(r.day.checked_neg(), FailKind::AbortNoFetch)?;
                r.hour = self.ck_k(r.hour.checked_neg(), FailKind::AbortNoFetch)?;
                r.minutes = self.ck_k(r.minutes.checked_neg(), FailKind::AbortNoFetch)?;
                r.seconds = self.ck_k(r.seconds.checked_neg(), FailKind::AbortNoFetch)?;
                r.ns = self.ck_k(r.ns.checked_neg(), FailKind::AbortNoFetch)?;
            }
            Tk::Word(Word::Hence) => {
                self.bump();
            }
            _ => {
                self.apply_rel(r, true)?;
                return Some(true);
            }
        }
        self.apply_rel(r, false)?;
        Some(false)
    }

    /// digits_to_date_time port.
    fn digits_to_date_time(&mut self, t: TextInt) {
        if self.pc.dates_seen != 0
            && self.pc.year_digits == 0
            && self.pc.rels_seen == 0
            && (self.pc.times_seen != 0 || 2 < t.digits)
        {
            self.pc.year_seen = true;
            self.pc.year_val = t.val;
            self.pc.year_digits = t.digits;
        } else if t.digits > 4 {
            self.pc.dates_seen += 1;
            self.pc.day = t.val % 100;
            self.pc.month = (t.val / 100) % 100;
            self.pc.year_val = t.val / 10000;
            self.pc.year_digits = t.digits - 4;
        } else {
            self.pc.times_seen += 1;
            if t.digits <= 2 {
                self.pc.hour = t.val;
                self.pc.minutes = 0;
            } else {
                self.pc.hour = t.val / 100;
                self.pc.minutes = t.val % 100;
            }
            self.pc.sec = 0;
            self.pc.nsec = 0;
            self.pc.meridian = MER24;
        }
    }

    fn number_item(&mut self) -> Option<()> {
        let t = self.num_ti()?;
        self.digits_to_date_time(t);
        self.bump();
        Some(())
    }

    /// hybrid := tUNUMBER relunit_snumber
    fn hybrid_item(&mut self) -> Option<()> {
        let t = match self.peek() {
            Tk::Num {
                signed: false,
                val,
                digits,
                ..
            } => TextInt {
                neg: false,
                val,
                digits,
            },
            _ => return None,
        };
        if !matches!(self.at(1), Tk::Num { signed: true, .. }) {
            return None;
        }
        self.bump();
        let r = self.relsnum_unit()?;
        self.digits_to_date_time(t);
        self.apply_rel(r, false)
    }

    /// Apply a parsed relunit to pc->rel with ckd semantics
    /// (apply_relative_time factor=1); None on overflow.
    fn apply_rel(&mut self, r: Rel, fetch: bool) -> Option<()> {
        let k = if fetch {
            FailKind::AbortFetch
        } else {
            FailKind::AbortNoFetch
        };
        self.pc.rel.ns = self.ck_k(self.pc.rel.ns.checked_add(r.ns), k)?;
        self.pc.rel.seconds = self.ck_k(self.pc.rel.seconds.checked_add(r.seconds), k)?;
        self.pc.rel.minutes = self.ck_k(self.pc.rel.minutes.checked_add(r.minutes), k)?;
        self.pc.rel.hour = self.ck_k(self.pc.rel.hour.checked_add(r.hour), k)?;
        self.pc.rel.day = self.ck_k(self.pc.rel.day.checked_add(r.day), k)?;
        self.pc.rel.month = self.ck_k(self.pc.rel.month.checked_add(r.month), k)?;
        self.pc.rel.year = self.ck_k(self.pc.rel.year.checked_add(r.year), k)?;
        self.pc.rels_seen += 1;
        Some(())
    }

    /// zone item — returns (kind, defer).  defer=true when the
    /// item's tail can still take an extension (tDST, relunit, or
    /// zone offset after a bare tZONE/'T').
    fn zone_item(&mut self) -> Option<(ItemKind, bool)> {
        match self.peek() {
            Tk::Word(Word::LocalZone(v)) => {
                // local_zone := tLOCAL_ZONE [tDST]
                self.bump();
                self.pc.local_isdst = v;
                if self.eat(Tk::Word(Word::Dst)) {
                    self.pc.local_isdst = 1;
                    self.pc.dsts_seen += 1;
                    self.pc.local_zones_seen += 1;
                    return Some((ItemKind::LocalZone, false));
                }
                self.pc.local_zones_seen += 1;
                Some((ItemKind::LocalZone, true))
            }
            Tk::Word(Word::Zone(val, is_dst)) => {
                let (val, is_dst) = (val, is_dst);
                self.bump();
                self.pc.time_zone = val + if is_dst { 3600 } else { 0 };
                self.pc.zones_seen += 1;
                if !is_dst {
                    match self.peek() {
                        // tZONE tDST → time_zone = $1 + 3600.
                        Tk::Word(Word::Dst) => {
                            self.bump();
                            self.pc.time_zone = val + 3600;
                        }
                        // tZONE relunit_snumber — a signed number
                        // followed by a unit word.
                        Tk::Num { signed: true, .. }
                            if matches!(self.at(1), Tk::Word(Word::Unit(_, _))) =>
                        {
                            let r = self.relsnum_unit()?;
                            self.apply_rel(r, false)?;
                            debug_print_relative_time(&mut self.pc, "relative");
                        }
                        // tZONE tSNUMBER o_colon_minutes.  The empty
                        // o_colon_minutes reduction consults lookahead
                        // (defer); an explicit ':mm' does not.
                        Tk::Num { signed: true, .. } => {
                            let has_mm = matches!(self.at(1), Tk::Colon);
                            let off = self.hhmm_zone()?;
                            self.pc.time_zone =
                                self.ck_k(off.checked_add(val), FailKind::AbortNoFetch)?;
                            return Some((ItemKind::Zone, !has_mm));
                        }
                        _ => return Some((ItemKind::Zone, true)),
                    }
                }
                Some((ItemKind::Zone, false))
            }
            Tk::Ttem => {
                self.bump();
                self.pc.time_zone = -7 * HOUR;
                self.pc.zones_seen += 1;
                // 'T' relunit_snumber — commits once a signed
                // number follows, like the C shift-then-decide.
                if matches!(self.peek(), Tk::Num { signed: true, .. }) {
                    let r = self.relsnum_unit()?;
                    self.apply_rel(r, false)?;
                    debug_print_relative_time(&mut self.pc, "relative");
                    return Some((ItemKind::Zone, false));
                }
                Some((ItemKind::Zone, true))
            }
            _ => None,
        }
    }

    /// One grammar item — returns (kind, defer).  defer=true marks
    /// productions whose tail reduction consults lookahead in the C
    /// parser, so a pending '?' lex diagnostic prints before the
    /// item's "parsed X part" line.
    fn item(&mut self) -> Option<(ItemKind, bool)> {
        let start = self.pos;
        self.fail_kind = FailKind::None;

        // datetime: iso_8601_date 'T' iso_8601_time — once the
        // UNUM SNUM SNUM 'T' prefix is seen the C parser has
        // committed to the datetime production; failure is final.
        if matches!(self.at(0), Tk::Num { signed: false, .. })
            && matches!(self.at(1), Tk::Num { signed: true, .. })
            && matches!(self.at(2), Tk::Num { signed: true, .. })
            && matches!(self.at(3), Tk::Ttem)
        {
            self.iso_8601_datetime()?;
            return Some((ItemKind::Datetime, true));
        }

        match self.peek() {
            Tk::Word(Word::DayShift(_)) => self.rel_item().map(|d| (ItemKind::Relative, d)),
            Tk::Word(Word::Wday(_)) => self.day_item().map(|d| (ItemKind::Day, d)),
            Tk::Word(Word::Ordinal(_)) => {
                if let Some(d) = self.day_item() {
                    Some((ItemKind::Day, d))
                } else {
                    self.pos = start;
                    self.fail_kind = FailKind::None;
                    self.rel_item().map(|d| (ItemKind::Relative, d))
                }
            }
            Tk::Word(Word::Month(_)) => self.date_month().map(|d| (ItemKind::Date, d)),
            Tk::Word(Word::Zone(_, _)) | Tk::Word(Word::LocalZone(_)) | Tk::Ttem => {
                self.zone_item()
            }
            Tk::Word(Word::Unit(_, _)) => self.rel_item().map(|d| (ItemKind::Relative, d)),
            Tk::Jtem => {
                self.bump();
                self.pc.j_zones += 1;
                Some((ItemKind::J, false))
            }
            Tk::Num { signed: false, .. } => match self.at(1) {
                Tk::Colon => self.time_item().map(|d| (ItemKind::Time, d)),
                Tk::Slash => self.date_slash().map(|d| (ItemKind::Date, d)),
                Tk::Word(Word::Month(_)) => self.date_num_month().map(|d| (ItemKind::Date, d)),
                Tk::Word(Word::Wday(_)) => self.day_item().map(|d| (ItemKind::Day, d)),
                Tk::Word(Word::Meridian(_)) => self.time_item().map(|d| (ItemKind::Time, d)),
                Tk::Num { signed: true, .. } => {
                    // A tSNUMBER lookahead shifts past `number` in
                    // the C parser, committing to iso_8601_date /
                    // zone_offset / relunit_snumber — resolved by the
                    // token after the signed number.
                    match self.at(2) {
                        Tk::Num { signed: true, .. } => {
                            // iso_8601_date — the three-number shape
                            // is already verified, so this cannot fail.
                            self.iso_8601_date()?;
                            self.pc.dates_seen += 1;
                            Some((ItemKind::Date, true))
                        }
                        Tk::Word(Word::Unit(_, _)) => {
                            // hybrid := tUNUMBER relunit_snumber.
                            let t = match self.peek() {
                                Tk::Num {
                                    signed: false,
                                    val,
                                    digits,
                                    ..
                                } => TextInt {
                                    neg: false,
                                    val,
                                    digits,
                                },
                                _ => return None,
                            };
                            self.bump();
                            let r = self.relsnum_unit()?;
                            self.digits_to_date_time(t);
                            self.apply_rel(r, false)?;
                            Some((ItemKind::Hybrid, false))
                        }
                        _ => {
                            // iso_8601_time := tUNUMBER zone_offset.
                            // time_zone_hhmm failure is YYABORT — no
                            // fallback to `number`.
                            self.iso_8601_time()?;
                            self.pc.times_seen += 1;
                            Some((ItemKind::Time, true))
                        }
                    }
                }
                Tk::Word(Word::Unit(_, _)) => self.rel_item().map(|d| (ItemKind::Relative, d)),
                _ => {
                    if self.hybrid_item().is_some() {
                        return Some((ItemKind::Hybrid, false));
                    }
                    self.pos = start;
                    self.fail_kind = FailKind::None;
                    self.number_item().map(|()| (ItemKind::Number, true))
                }
            },
            Tk::Num { signed: true, .. } => self.rel_item().map(|d| (ItemKind::Relative, d)),
            Tk::Dec { .. } => self.rel_item().map(|d| (ItemKind::Relative, d)),
            _ => None,
        }
    }

    fn parse_items(&mut self) -> Option<()> {
        while self.peek() != Tk::End {
            // The item's whole debug block (mid-parse warnings and
            // relative prints plus the "parsed X part" line) is
            // appended contiguously; last_mark lets a deferred last
            // item move behind a pending lex diagnostic on failure.
            let mark = self.pc.dbg.len();
            let (kind, defer) = match self.item() {
                Some(kd) => kd,
                None => {
                    self.pc.dbg.truncate(mark);
                    return None;
                }
            };
            self.last_mark = mark;
            self.last_defer = defer;
            // item: action — relative/hybrid print the cumulative
            // relative values; everything else prints current time.
            let (name, relative) = match kind {
                ItemKind::Datetime => ("datetime", false),
                ItemKind::Time => ("time", false),
                ItemKind::LocalZone => ("local_zone", false),
                ItemKind::J => ("J", false),
                ItemKind::Zone => ("zone", false),
                ItemKind::Date => ("date", false),
                ItemKind::Day => ("day", false),
                ItemKind::Relative => ("relative", true),
                ItemKind::Number => ("number", false),
                ItemKind::Hybrid => ("hybrid", true),
            };
            if relative {
                debug_print_relative_time(&mut self.pc, name);
            } else {
                debug_print_current_time(&mut self.pc, name);
            }
        }
        self.completed = true;
        Some(())
    }
}

fn i32v(v: i64) -> Option<i32> {
    if v < i64::from(i32::MIN) || v > i64::from(i32::MAX) {
        None
    } else {
        Some(v as i32)
    }
}

/// Timezone context for parse_datetime2's tzdefault/tzstring
/// parameters and the --debug transcript.
struct TzInfo {
    /// TZ="..." prefix value (unescaped), if present.
    prefix: Option<Vec<u8>>,
    /// getenv("TZ") captured before any prefix was applied.
    env: Option<Vec<u8>>,
}

impl TzInfo {
    /// tzstring: the prefix value if given, else the environment
    /// value (NULL when neither exists).
    fn tzstring(&self) -> Option<&[u8]> {
        self.prefix.as_deref().or(self.env.as_deref())
    }
}

/// Result of parse_datetime_ex: the parsed time plus the --debug
/// transcript (empty when debug is off).
pub struct ParseResult {
    pub ts: Option<Ts>,
    pub transcript: Vec<u8>,
}

fn get_env_tz() -> Option<Vec<u8>> {
    // SAFETY: getenv returns a valid C string or NULL.
    unsafe {
        let p = libc::getenv(c"TZ".as_ptr());
        if p.is_null() {
            None
        } else {
            Some(std::ffi::CStr::from_ptr(p).to_bytes().to_vec())
        }
    }
}

fn set_env_tz(v: Option<&[u8]>) {
    // SAFETY: setenv/unsetenv/tzset; single-threaded tool.
    unsafe {
        match v {
            Some(val) => {
                if let Ok(c) = CString::new(val) {
                    libc::setenv(c"TZ".as_ptr(), c.as_ptr(), 1);
                }
            }
            None => {
                libc::unsetenv(c"TZ".as_ptr());
            }
        }
        libc::tzset();
    }
}

/// Parse a -d date string relative to `base`.
pub fn parse_datetime(s: &[u8], base: &Ts) -> Option<Ts> {
    parse_datetime_ex(s, base, false).ts
}

/// parse_datetime2 port: `debug` enables the gnulib --debug
/// transcript, returned in `transcript` (stderr-format bytes with
/// the hardcoded "date: " herald).
pub fn parse_datetime_ex(s: &[u8], base: &Ts, debug: bool) -> ParseResult {
    // Skip leading blanks (c_isspace).
    let mut p = s;
    while let Some((&c, rest)) = p.split_first() {
        if is_space(c) {
            p = rest;
        } else {
            break;
        }
    }

    // Optional TZ="..." prefix (only \\ and \" escapes are valid;
    // anything else rejects the whole prefix).
    let mut tz_prefix: Option<Vec<u8>> = None;
    if p.len() >= 4 && &p[..4] == b"TZ=\"" {
        let tzbase = &p[4..];
        let mut val = Vec::new();
        let mut j = 0usize;
        let mut ok = false;
        while j < tzbase.len() {
            let c = tzbase[j];
            if c == b'\\' {
                if j + 1 < tzbase.len() && (tzbase[j + 1] == b'\\' || tzbase[j + 1] == b'"') {
                    val.push(tzbase[j + 1]);
                    j += 2;
                    continue;
                }
                break;
            }
            if c == b'"' {
                ok = true;
                break;
            }
            val.push(c);
            j += 1;
        }
        if ok {
            let mut k = j + 1;
            while k < tzbase.len() && is_space(tzbase[k]) {
                k += 1;
            }
            tz_prefix = Some(val);
            p = &tzbase[k..];
        }
    }

    // Capture the environment timezone before applying the prefix.
    let env_tz = get_env_tz();

    // The empty string parses like "0".
    if p.is_empty() {
        p = b"0";
    }

    let tzinfo = TzInfo {
        prefix: tz_prefix,
        env: env_tz,
    };

    // gnulib uses a private timezone_t for the prefix; mutating the
    // process TZ around the whole parse is the equivalent.
    let saved_tz = if tzinfo.prefix.is_some() {
        let old = tzinfo.env.clone();
        set_env_tz(tzinfo.prefix.as_deref());
        Some(old)
    } else {
        None
    };

    let result = parse_datetime_inner(p, base, debug, &tzinfo);

    if let Some(old) = saved_tz {
        set_env_tz(old.as_deref());
    }
    result
}

/// Inner parse (no TZ handling) — split so the TZ wrapper can
/// save/restore the environment around it.
fn parse_datetime_inner(s: &[u8], base: &Ts, debug: bool, tzinfo: &TzInfo) -> ParseResult {
    let mut pc = Pc {
        year_val: 0,
        year_digits: 0,
        month: 0,
        day: 0,
        hour: 0,
        minutes: 0,
        sec: 0,
        nsec: 0,
        meridian: MER24,
        base_isdst: 0,
        times_seen: 0,
        dates_seen: 0,
        days_seen: 0,
        rels_seen: 0,
        j_zones: 0,
        zones_seen: 0,
        time_zone: 0,
        day_ordinal: 0,
        day_number: 0,
        rel: Rel::default(),
        timespec_seen: false,
        timespec: Ts::default(),
        year_seen: false,
        local_zones_seen: 0,
        local_isdst: 0,
        dsts_seen: 0,
        lz: [None, None],
        debug,
        dbg: Vec::new(),
        debug_dates_seen: false,
        debug_days_seen: false,
        debug_times_seen: false,
        debug_local_zones_seen: false,
        debug_zones_seen: false,
        debug_year_seen: false,
        debug_ordinal_day_seen: false,
    };
    seed_pc(&mut pc, base);

    let lexed = lex(s, &pc.lz);
    let mut parser = Parser {
        toks: &lexed.toks,
        pos: 0,
        pc,
        completed: false,
        last_mark: 0,
        last_defer: false,
        fail_kind: FailKind::None,
    };

    // '@' timespec must be the entire spec (spec: timespec), and a
    // pending lex failure still counts as a lookahead error.
    if parser.peek() == Tk::At {
        parser.bump();
        if let Some(ts) = parser.seconds() {
            // spec: timespec reduces without consulting lookahead,
            // so the debug line prints even when parsing fails.
            parser.pc.timespec_seen = true;
            parser.pc.timespec = ts;
            debug_print_current_time(&mut parser.pc, "number of seconds");
            if parser.peek() == Tk::End && lexed.fail.is_none() {
                let out = finish(&mut parser.pc, tzinfo);
                return ParseResult {
                    ts: out,
                    transcript: parser.pc.dbg,
                };
            }
        }
        return parse_fail(parser, &lexed, s);
    }

    let items_ok = parser.parse_items().is_some() && lexed.fail.is_none();
    if !items_ok {
        return parse_fail(parser, &lexed, s);
    }

    let out = finish(&mut parser.pc, tzinfo);
    ParseResult {
        ts: out,
        transcript: parser.pc.dbg,
    }
}

/// yyparse-failure path: emit the debug "parsing failed" lines.
/// When the parser consumed every real token and the lexer hit an
/// unknown word/overflow, the C parser fetched that '?' as the
/// lookahead for the LAST item's tail reduction — so a deferred
/// item's "parsed X part" block prints after the lex diagnostic.
fn parse_fail(mut parser: Parser, lexed: &Lexed, input: &[u8]) -> ParseResult {
    let n = input.len();
    // The '?' was fetched as lookahead iff the parser consumed all
    // real tokens (items done, or '@' spec reached End).
    let at_end = parser.completed || parser.pos >= lexed.toks.len() - 1;
    // A pending lex diagnostic is only emitted when the parser actually
    // fetched the failing lookahead — an AbortNoFetch abort ran on an
    // all-default reduction chain and never lexed past the last token.
    let lex_pending = lexed.fail.is_some() && at_end && parser.fail_kind != FailKind::AbortNoFetch;
    let (stopped, word) = match &lexed.fail {
        Some((off, w)) if lex_pending => (*off, w.clone()),
        _ => {
            // pc->input sits past the last token the lexer returned:
            // past the lookahead that caused a syntax error or an
            // abort after a non-default reduction fetched lookahead;
            // past the last shifted token when an action YYABORT'd
            // on an all-default reduction chain.
            let idx = match parser.fail_kind {
                FailKind::AbortNoFetch => parser.pos.saturating_sub(1),
                _ => parser.pos.min(lexed.toks.len() - 1),
            };
            (lexed.ends.get(idx).copied().unwrap_or(n), None)
        }
    };
    let emit_unknown = |parser: &mut Parser| {
        if let Some(w) = &word {
            let mut line = b"error: unknown word '".to_vec();
            line.extend_from_slice(w);
            line.extend_from_slice(b"'\n");
            dbg_line(&mut parser.pc, &line);
        }
    };
    if lex_pending && parser.completed && parser.last_defer {
        // Move the last item's debug block behind the lex diagnostic.
        let saved = parser.pc.dbg.split_off(parser.last_mark);
        emit_unknown(&mut parser);
        parser.pc.dbg.extend_from_slice(&saved);
    } else {
        emit_unknown(&mut parser);
    }
    if parser.pc.debug {
        if stopped >= n {
            dbg_fstr(&mut parser.pc, "error: parsing failed\n");
        } else {
            let mut line = b"error: parsing failed, stopped at '".to_vec();
            line.extend_from_slice(&input[stopped.min(n)..]);
            line.extend_from_slice(b"'\n");
            dbg_line(&mut parser.pc, &line);
        }
    }
    ParseResult {
        ts: None,
        transcript: parser.pc.dbg,
    }
}

/// Zeroed libc::tm for mktime/localtime calls.
fn zero_tm() -> libc::tm {
    libc::tm {
        tm_sec: 0,
        tm_min: 0,
        tm_hour: 0,
        tm_mday: 0,
        tm_mon: 0,
        tm_year: 0,
        tm_wday: 0,
        tm_yday: 0,
        tm_isdst: 0,
        tm_gmtoff: 0,
        tm_zone: std::ptr::null_mut(),
    }
}

/// Zone abbreviation for populate_local_time_zone_table: tm_zone
/// when non-empty (glibc), else strftime %Z.  None = absent.
fn tm_zone_name(tm: &libc::tm) -> Option<Vec<u8>> {
    // SAFETY: tm_zone is a valid NUL-terminated string or NULL.
    unsafe {
        if !tm.tm_zone.is_null() {
            let c = std::ffi::CStr::from_ptr(tm.tm_zone);
            if !c.to_bytes().is_empty() {
                return Some(c.to_bytes().to_vec());
            }
        }
    }
    let v = strftime_bytes(b"%Z\0", tm);
    if v.is_empty() {
        None
    } else {
        Some(v)
    }
}

/// populate_local_time_zone_table port.
fn populate_lz(lz: &mut [Option<(Vec<u8>, i32)>; 2], tm: &libc::tm) {
    let idx = if lz[0].is_some() { 1 } else { 0 };
    lz[idx] = tm_zone_name(tm).map(|n| (n, tm.tm_isdst));
    if idx == 0 {
        lz[1] = None;
    }
}

/// Seed pc broken-down fields from base (localtime of base.sec),
/// then probe the local-zone table over the next three calendar
/// quarters like parse_datetime_body.
fn seed_pc(pc: &mut Pc, base: &Ts) {
    let mut tm = zero_tm();
    let t = base.sec as libc::time_t;
    // SAFETY: localtime_r fills tm on success.
    let ok = unsafe { libc::localtime_r(&t, &mut tm) };
    if ok.is_null() {
        pc.year_val = 1970;
        pc.month = 1;
        pc.day = 1;
        pc.hour = 0;
        pc.minutes = 0;
        pc.sec = 0;
        return;
    }
    pc.year_val = i64::from(tm.tm_year) + 1900;
    pc.year_digits = 0;
    pc.month = i64::from(tm.tm_mon) + 1;
    pc.day = i64::from(tm.tm_mday);
    pc.hour = i64::from(tm.tm_hour);
    pc.minutes = i64::from(tm.tm_min);
    pc.sec = i64::from(tm.tm_sec);
    pc.nsec = base.nsec;
    pc.meridian = MER24;
    pc.base_isdst = tm.tm_isdst;

    // populate_local_time_zone_table(&pc, &tmp)
    populate_lz(&mut pc.lz, &tm);

    // Probe the next three calendar quarters for a tm_isdst
    // different from the one already recorded.
    for quarter in 1..=3i64 {
        let probe = match base.sec.checked_add(quarter * 90 * 24 * 60 * 60) {
            Some(v) => v,
            None => break,
        };
        let mut ptm = zero_tm();
        let pt = probe as libc::time_t;
        // SAFETY: localtime_r fills ptm on success.
        if unsafe { libc::localtime_r(&pt, &mut ptm) }.is_null() {
            continue;
        }
        let need = match &pc.lz[0] {
            None => true,
            Some((_, isdst)) => ptm.tm_isdst != *isdst,
        };
        if need {
            populate_lz(&mut pc.lz, &ptm);
            if let Some(second) = pc.lz[1].clone() {
                if pc.lz[0].as_ref().is_some_and(|e| e.0 == second.0) {
                    // Same abbreviation for standard and daylight —
                    // the DST-ness is unknowable.
                    pc.lz[0] = Some((second.0, -1));
                    pc.lz[1] = None;
                }
                break;
            }
        }
    }
}

/// Field-wise copy of a libc::tm (libc::tm is not Copy on all
/// platforms).
fn tm_clone(t: &libc::tm) -> libc::tm {
    libc::tm {
        tm_sec: t.tm_sec,
        tm_min: t.tm_min,
        tm_hour: t.tm_hour,
        tm_mday: t.tm_mday,
        tm_mon: t.tm_mon,
        tm_year: t.tm_year,
        tm_wday: t.tm_wday,
        tm_yday: t.tm_yday,
        tm_isdst: t.tm_isdst,
        tm_gmtoff: t.tm_gmtoff,
        tm_zone: t.tm_zone,
    }
}

/// mktime_z port: the process TZ is already the effective zone
/// (set by the TZ="..." wrapper), so this is a plain mktime with
/// gnulib's tm_yday>=0 success check and copy-back semantics.
/// Returns the epoch, or -1 on failure (tm left unchanged).
fn mktime_z(tm: &mut libc::tm) -> i64 {
    let mut t2 = tm_clone(tm);
    t2.tm_yday = -1;
    t2.tm_wday = -1;
    t2.tm_gmtoff = 0;
    t2.tm_zone = std::ptr::null_mut();
    // SAFETY: t2 is a valid, fully-initialized libc::tm.
    let t = unsafe { libc::mktime(&mut t2) } as i64;
    if t2.tm_yday >= 0 {
        *tm = t2;
        t
    } else {
        -1
    }
}

/// mktime_ok port for the epilogue's libc::tm pair.
fn mktime_ok_z(tm0: &libc::tm, tm1: &libc::tm) -> bool {
    tm1.tm_wday >= 0
        && tm0.tm_sec == tm1.tm_sec
        && tm0.tm_min == tm1.tm_min
        && tm0.tm_hour == tm1.tm_hour
        && tm0.tm_mday == tm1.tm_mday
        && tm0.tm_mon == tm1.tm_mon
        && tm0.tm_year == tm1.tm_year
}

/// "input timezone: ..." epilogue line.
fn dbg_input_timezone(pc: &mut Pc, tzinfo: &TzInfo) {
    let mut line = b"input timezone: ".to_vec();
    if pc.timespec_seen {
        line.extend_from_slice(b"'@timespec' - always UTC");
    } else if pc.zones_seen != 0 {
        line.extend_from_slice(b"parsed date/time string");
    } else if let Some(tz) = tzinfo.tzstring() {
        if tzinfo.prefix.is_some() {
            line.extend_from_slice(b"TZ=\"");
            line.extend_from_slice(tz);
            line.extend_from_slice(b"\" in date string");
        } else if tz == b"UTC0" {
            line.extend_from_slice(b"TZ=\"UTC0\" environment value or -u");
        } else {
            line.extend_from_slice(b"TZ=\"");
            line.extend_from_slice(tz);
            line.extend_from_slice(b"\" environment value");
        }
    } else {
        line.extend_from_slice(b"system default");
    }
    if pc.local_zones_seen != 0 && pc.zones_seen == 0 && 0 < pc.local_isdst {
        line.extend_from_slice(b", dst");
    }
    if pc.zones_seen != 0 {
        line.extend_from_slice(b" (");
        line.extend_from_slice(&time_zone_str(pc.time_zone));
        line.push(b')');
    }
    line.push(b'\n');
    dbg_line(pc, &line);
}

/// debug_mktime_not_ok port.
fn debug_mktime_not_ok(pc: &mut Pc, tm0: &libc::tm, tm1: &libc::tm, time_zone_seen: bool) {
    if !pc.debug {
        return;
    }
    let eq_sec = tm0.tm_sec == tm1.tm_sec;
    let eq_min = tm0.tm_min == tm1.tm_min;
    let eq_hour = tm0.tm_hour == tm1.tm_hour;
    let eq_mday = tm0.tm_mday == tm1.tm_mday;
    let eq_month = tm0.tm_mon == tm1.tm_mon;
    let eq_year = tm0.tm_year == tm1.tm_year;
    let dst_shift = eq_sec && eq_min && !eq_hour && eq_mday && eq_month && eq_year;

    dbg_fstr(pc, "error: invalid date/time value:\n");
    let u = debug_strfdatetime(Some(pc), tm0);
    let mut line = b"    user provided time: '".to_vec();
    line.extend_from_slice(&u);
    line.extend_from_slice(b"'\n");
    dbg_line(pc, &line);
    let n = debug_strfdatetime(Some(pc), tm1);
    let mut line = b"       normalized time: '".to_vec();
    line.extend_from_slice(&n);
    line.extend_from_slice(b"'\n");
    dbg_line(pc, &line);

    // Marker line: "                                 %4s %2s %2s %2s %2s %2s"
    // — 33 spaces, space-separated fixed-width fields, trailing
    // whitespace trimmed (the C format is fixed-width).
    let fields: [(bool, usize, &[u8]); 6] = [
        (eq_year, 4, b"----"),
        (eq_month, 2, b"--"),
        (eq_mday, 2, b"--"),
        (eq_hour, 2, b"--"),
        (eq_min, 2, b"--"),
        (eq_sec, 2, b"--"),
    ];
    let mut marker = vec![b' '; 33];
    for (i, (eq, width, mark)) in fields.iter().enumerate() {
        if i > 0 {
            marker.push(b' ');
        }
        if *eq {
            marker.extend(std::iter::repeat(b' ').take(*width));
        } else {
            marker.extend_from_slice(mark);
        }
    }
    while marker.last() == Some(&b' ') {
        marker.pop();
    }
    marker.push(b'\n');
    dbg_line(pc, &marker);

    dbg_fstr(pc, "     possible reasons:\n");
    if dst_shift {
        dbg_fstr(pc, "       nonexistent due to daylight-saving time;\n");
    }
    if !eq_mday && !eq_month {
        dbg_fstr(pc, "       invalid day/month combination;\n");
    }
    dbg_fstr(pc, "       numeric values overflow;\n");
    let reason: &[u8] = if time_zone_seen {
        b"incorrect timezone"
    } else {
        b"missing timezone"
    };
    let mut line = b"       ".to_vec();
    line.extend_from_slice(reason);
    line.push(b'\n');
    dbg_line(pc, &line);
}

/// "final:" epilogue block — runs on success only.
fn dbg_final(pc: &mut Pc, tzinfo: &TzInfo, ts: Ts) {
    if !pc.debug {
        return;
    }
    // timezone: ...
    let mut line = Vec::new();
    match tzinfo.tzstring() {
        None => line.extend_from_slice(b"timezone: system default\n"),
        Some(tz) if tz == b"UTC0" => line.extend_from_slice(b"timezone: Universal Time\n"),
        Some(tz) => {
            line.extend_from_slice(b"timezone: TZ=\"");
            line.extend_from_slice(tz);
            line.extend_from_slice(b"\" environment value\n");
        }
    }
    dbg_line(pc, &line);

    let mut line = format!("final: {}.{:09} (epoch-seconds)\n", ts.sec, ts.nsec).into_bytes();
    dbg_line(pc, &line);
    line.clear();

    // final: <UTC rendering> (UTC)
    let t = ts.sec as libc::time_t;
    let mut gmt = zero_tm();
    // SAFETY: gmtime_r fills gmt on success.
    if !unsafe { libc::gmtime_r(&t, &mut gmt) }.is_null() {
        let u = debug_strfdatetime(None, &gmt);
        let mut line = b"final: ".to_vec();
        line.extend_from_slice(&u);
        line.extend_from_slice(b" (UTC)\n");
        dbg_line(pc, &line);
    }

    // final: <local rendering> (UTC±off)
    let mut lmt = zero_tm();
    // SAFETY: localtime_r fills lmt on success (effective TZ).
    if !unsafe { libc::localtime_r(&t, &mut lmt) }.is_null() {
        let u = debug_strfdatetime(None, &lmt);
        let mut line = b"final: ".to_vec();
        line.extend_from_slice(&u);
        line.extend_from_slice(b" (UTC");
        line.extend_from_slice(&time_zone_str(lmt.tm_gmtoff));
        line.extend_from_slice(b")\n");
        dbg_line(pc, &line);
    }
}

/// parse_datetime_body epilogue — everything after yyparse.
fn finish(pc: &mut Pc, tzinfo: &TzInfo) -> Option<Ts> {
    if pc.debug {
        dbg_input_timezone(pc, tzinfo);
    }

    let result = if pc.timespec_seen {
        Some(pc.timespec)
    } else {
        finish_body(pc)
    };

    if let Some(ts) = result {
        dbg_final(pc, tzinfo, ts);
        Some(ts)
    } else {
        None
    }
}

/// The non-timespec branch of parse_datetime_body.
fn finish_body(pc: &mut Pc) -> Option<Ts> {
    // Multiple-category check (bitwise-or of the category counts).
    let cats = pc.times_seen
        | pc.dates_seen
        | pc.days_seen
        | pc.dsts_seen
        | (pc.j_zones + pc.local_zones_seen + pc.zones_seen);
    if cats > 1 {
        if pc.debug {
            if pc.times_seen > 1 {
                dbg_fstr(pc, "error: seen multiple time parts\n");
            }
            if pc.dates_seen > 1 {
                dbg_fstr(pc, "error: seen multiple date parts\n");
            }
            if pc.days_seen > 1 {
                dbg_fstr(pc, "error: seen multiple days parts\n");
            }
            if pc.dsts_seen > 1 {
                dbg_fstr(pc, "error: seen multiple daylight-saving parts\n");
            }
            if pc.j_zones + pc.local_zones_seen + pc.zones_seen > 1 {
                dbg_fstr(pc, "error: seen multiple time-zone parts\n");
            }
        }
        return None;
    }

    // Build the struct tm fields.
    let mut tm = zero_tm();

    // to_tm_year (debug-aware).
    let mut year = pc.year_val;
    if 0 <= year && pc.year_digits == 2 {
        year += if year < 69 { 2000 } else { 1900 };
        if pc.debug {
            let line = format!(
                "warning: adjusting year value {} to {}\n",
                pc.year_val, year
            )
            .into_bytes();
            dbg_line(pc, &line);
        }
    }
    let tm_year = if year < 0 {
        (-1900i64).checked_sub(year)
    } else {
        year.checked_sub(1900)
    };
    let tm_year_ok = tm_year.is_some_and(|y| i32::try_from(y).is_ok());
    if !tm_year_ok && pc.debug {
        let line = format!("error: out-of-range year {}\n", year).into_bytes();
        dbg_line(pc, &line);
    }
    let mon_ok = pc
        .month
        .checked_sub(1)
        .is_some_and(|m| i32::try_from(m).is_ok());
    let day_ok = i32::try_from(pc.day).is_ok();
    if !(tm_year_ok && mon_ok && day_ok) {
        if pc.debug {
            dbg_fstr(pc, "error: year, month, or day overflow\n");
        }
        return None;
    }
    tm.tm_year = tm_year.unwrap() as i32;
    tm.tm_mon = (pc.month - 1) as i32;
    tm.tm_mday = pc.day as i32;

    // Time fields.
    if pc.times_seen != 0 || (pc.rels_seen != 0 && pc.dates_seen == 0 && pc.days_seen == 0) {
        let h = match to_hour(pc.hour, pc.meridian) {
            Some(v) => v,
            None => {
                let mrd: &[u8] = if pc.meridian == MERAM {
                    b"am"
                } else if pc.meridian == MERPM {
                    b"pm"
                } else {
                    b""
                };
                if pc.debug {
                    let mut line = format!("error: invalid hour {}", pc.hour).into_bytes();
                    line.extend_from_slice(mrd);
                    line.push(b'\n');
                    dbg_line(pc, &line);
                }
                return None;
            }
        };
        tm.tm_hour = h;
        tm.tm_min = pc.minutes as i32;
        tm.tm_sec = pc.sec as i32;
        if pc.debug {
            let s = debug_strftime(
                i64::from(tm.tm_hour),
                i64::from(tm.tm_min),
                i64::from(tm.tm_sec),
            );
            let mut line = if pc.times_seen != 0 {
                b"using specified time as starting value: '".to_vec()
            } else {
                b"using current time as starting value: '".to_vec()
            };
            line.extend_from_slice(&s);
            line.extend_from_slice(b"'\n");
            dbg_line(pc, &line);
        }
    } else {
        tm.tm_hour = 0;
        tm.tm_min = 0;
        tm.tm_sec = 0;
        pc.nsec = 0;
        if pc.debug {
            dbg_fstr(pc, "warning: using midnight as starting time: 00:00:00\n");
        }
    }

    // tm_isdst: -1 when any of dates/days/times seen, else base's;
    // local_zone overrides.
    if (pc.dates_seen | pc.days_seen | pc.times_seen) != 0 {
        tm.tm_isdst = -1;
    } else {
        tm.tm_isdst = pc.base_isdst;
    }
    if pc.local_zones_seen != 0 {
        tm.tm_isdst = pc.local_isdst;
    }

    let tm0 = tm_clone(&tm);
    tm.tm_wday = -1;

    let mut start = mktime_z(&mut tm);

    if !mktime_ok_z(&tm0, &tm) {
        let mut repaired = false;
        let time_zone_seen = pc.zones_seen != 0;
        if time_zone_seen {
            // Guard against falsely reporting errors near the
            // time_t boundaries: retry under TZ="XXX±off".
            let mut tz2 = b"XXX".to_vec();
            tz2.extend_from_slice(&time_zone_str(pc.time_zone));
            let saved = get_env_tz();
            set_env_tz(Some(&tz2));
            let mut tm_r = tm_clone(&tm0);
            tm_r.tm_wday = -1;
            start = mktime_z(&mut tm_r);
            repaired = mktime_ok_z(&tm0, &tm_r);
            set_env_tz(saved.as_deref());
            if repaired {
                tm = tm_r;
            }
        }
        if !repaired {
            debug_mktime_not_ok(pc, &tm0, &tm, time_zone_seen);
            return None;
        }
    }

    // Weekday adjustment (days_seen && !dates_seen).
    if pc.days_seen != 0 && pc.dates_seen == 0 {
        tm.tm_yday = -1;
        let wday = i64::from(tm.tm_wday);
        let day_ordinal = pc.day_ordinal - i64::from(0 < pc.day_ordinal && wday != pc.day_number);
        let incr = day_ordinal
            .checked_mul(7)
            .and_then(|d| d.checked_add((pc.day_number - wday + 7).rem_euclid(7)))
            .and_then(|d| i32::try_from(d).ok())
            .and_then(|d| tm.tm_mday.checked_add(d));
        if let Some(mday) = incr {
            tm.tm_mday = mday;
            tm.tm_isdst = -1;
            start = mktime_z(&mut tm);
        }
        if tm.tm_yday < 0 {
            if pc.debug {
                let days = str_days(pc);
                let dt = debug_strfdatetime(Some(pc), &tm);
                let mut line = b"error: day '".to_vec();
                line.extend_from_slice(&days);
                line.extend_from_slice(b"' (day ordinal=");
                line.extend_from_slice(pc.day_ordinal.to_string().as_bytes());
                line.extend_from_slice(b" number=");
                line.extend_from_slice(pc.day_number.to_string().as_bytes());
                line.extend_from_slice(b") resulted in an invalid date: '");
                line.extend_from_slice(&dt);
                line.extend_from_slice(b"'\n");
                dbg_line(pc, &line);
            }
            return None;
        }
        if pc.debug {
            let days = str_days(pc);
            let dt = debug_strfdatetime(Some(pc), &tm);
            let mut line = b"new start date: '".to_vec();
            line.extend_from_slice(&days);
            line.extend_from_slice(b"' is '");
            line.extend_from_slice(&dt);
            line.extend_from_slice(b"'\n");
            dbg_line(pc, &line);
        }
    }

    if pc.debug {
        if pc.dates_seen == 0 && pc.days_seen == 0 {
            let d = debug_strfdate(tm.tm_year, tm.tm_mon, tm.tm_mday);
            let mut line = b"using current date as starting value: '".to_vec();
            line.extend_from_slice(&d);
            line.extend_from_slice(b"'\n");
            dbg_line(pc, &line);
        }
        if pc.days_seen != 0 && pc.dates_seen != 0 {
            let days = str_days(pc);
            let mut line = b"warning: day (".to_vec();
            line.extend_from_slice(&days);
            line.extend_from_slice(b") ignored when explicit dates are given\n");
            dbg_line(pc, &line);
        }
        let dt = debug_strfdatetime(Some(pc), &tm);
        let mut line = b"starting date/time: '".to_vec();
        line.extend_from_slice(&dt);
        line.extend_from_slice(b"'\n");
        dbg_line(pc, &line);
    }

    // Relative year/month/day.
    if pc.rel.year != 0 || pc.rel.month != 0 || pc.rel.day != 0 {
        if pc.debug {
            if (pc.rel.year != 0 || pc.rel.month != 0) && tm.tm_mday != 15 {
                dbg_fstr(
                    pc,
                    "warning: when adding relative months/years, it is recommended to specify the 15th of the months\n",
                );
            }
            if pc.rel.day != 0 && tm.tm_hour != 12 {
                dbg_fstr(
                    pc,
                    "warning: when adding relative days, it is recommended to specify noon\n",
                );
            }
        }
        let year = i64::from(tm.tm_year)
            .checked_add(pc.rel.year)
            .and_then(|v| i32::try_from(v).ok());
        let month = i64::from(tm.tm_mon)
            .checked_add(pc.rel.month)
            .and_then(|v| i32::try_from(v).ok());
        let day = i64::from(tm.tm_mday)
            .checked_add(pc.rel.day)
            .and_then(|v| i32::try_from(v).ok());
        let (year, month, day) = match (year, month, day) {
            (Some(y), Some(m), Some(d)) => (y, m, d),
            _ => {
                if pc.debug {
                    // gnulib: dbg_printf (_("error: %s:%d\n"),
                    // __FILE__, __LINE__) — bison #line maps this to
                    // parse-datetime.y line 2158.
                    dbg_fstr(pc, "error: parse-datetime.y:2158\n");
                }
                return None;
            }
        };
        tm.tm_year = year;
        tm.tm_mon = month;
        tm.tm_mday = day;
        tm.tm_hour = tm0.tm_hour;
        tm.tm_min = tm0.tm_min;
        tm.tm_sec = tm0.tm_sec;
        tm.tm_isdst = tm0.tm_isdst;
        tm.tm_wday = -1;
        start = mktime_z(&mut tm);
        if tm.tm_wday < 0 {
            if pc.debug {
                let dt = debug_strfdatetime(Some(pc), &tm);
                let mut line =
                    b"error: adding relative date resulted in an invalid date: '".to_vec();
                line.extend_from_slice(&dt);
                line.extend_from_slice(b"'\n");
                dbg_line(pc, &line);
            }
            return None;
        }
        if pc.debug {
            let line = format!(
                "after date adjustment ({:+} years, {:+} months, {:+} days),\n",
                pc.rel.year, pc.rel.month, pc.rel.day
            )
            .into_bytes();
            dbg_line(pc, &line);
            let dt = debug_strfdatetime(Some(pc), &tm);
            let mut line = b"    new date/time = '".to_vec();
            line.extend_from_slice(&dt);
            line.extend_from_slice(b"'\n");
            dbg_line(pc, &line);

            if tm0.tm_isdst != -1 && tm.tm_isdst != tm0.tm_isdst {
                dbg_fstr(
                    pc,
                    "warning: daylight saving time changed after date adjustment\n",
                );
            }
            if pc.rel.day == 0 && (tm.tm_mday != day || (pc.rel.month == 0 && tm.tm_mon != month)) {
                dbg_fstr(
                    pc,
                    "warning: month/year adjustment resulted in shifted dates:\n",
                );
                let mut line = b"     adjusted Y M D: ".to_vec();
                line.extend_from_slice(&tm_year_str(year));
                line.extend_from_slice(format!(" {:02} {:02}\n", month + 1, day).as_bytes());
                dbg_line(pc, &line);
                let mut line = b"   normalized Y M D: ".to_vec();
                line.extend_from_slice(&tm_year_str(tm.tm_year));
                line.extend_from_slice(
                    format!(" {:02} {:02}\n", tm.tm_mon + 1, tm.tm_mday).as_bytes(),
                );
                dbg_line(pc, &line);
            }
        }
    }

    // Zone adjustment.
    if pc.zones_seen != 0 {
        let utcoff = tm.tm_gmtoff;
        match pc
            .time_zone
            .checked_sub(utcoff)
            .and_then(|delta| start.checked_sub(delta))
        {
            Some(t1) => start = t1,
            None => {
                if pc.debug {
                    let line = format!("error: timezone {} caused time_t overflow\n", pc.time_zone)
                        .into_bytes();
                    dbg_line(pc, &line);
                }
                return None;
            }
        }
    }

    if pc.debug {
        let dt = debug_strfdatetime(Some(pc), &tm);
        let mut line = b"'".to_vec();
        line.extend_from_slice(&dt);
        line.extend_from_slice(b"' = ");
        line.extend_from_slice(start.to_string().as_bytes());
        line.extend_from_slice(b" epoch-seconds\n");
        dbg_line(pc, &line);
    }

    // Relative hour/minute/second/nanosecond.
    let sum_ns = match pc.nsec.checked_add(pc.rel.ns) {
        Some(v) => v,
        None => {
            if pc.debug {
                dbg_fstr(pc, "error: adding relative time caused an overflow\n");
            }
            return None;
        }
    };
    let normalized_ns = sum_ns.rem_euclid(BILLION);
    let d4 = (sum_ns - normalized_ns) / BILLION;
    let t4 = pc
        .rel
        .hour
        .checked_mul(3600)
        .and_then(|d| start.checked_add(d))
        .and_then(|t| {
            pc.rel
                .minutes
                .checked_mul(60)
                .and_then(|d| t.checked_add(d))
        })
        .and_then(|t| t.checked_add(pc.rel.seconds))
        .and_then(|t| t.checked_add(d4));
    let t4 = match t4 {
        Some(v) => v,
        None => {
            if pc.debug {
                dbg_fstr(pc, "error: adding relative time caused an overflow\n");
            }
            return None;
        }
    };
    let result = Ts {
        sec: t4,
        nsec: normalized_ns,
    };

    if pc.debug && (pc.rel.hour | pc.rel.minutes | pc.rel.seconds | pc.rel.ns) != 0 {
        let mut line = format!(
            "after time adjustment ({:+} hours, {:+} minutes, {:+} seconds, {:+} ns),\n",
            pc.rel.hour, pc.rel.minutes, pc.rel.seconds, pc.rel.ns
        )
        .into_bytes();
        dbg_line(pc, &line);
        line = format!("    new time = {} epoch-seconds\n", t4).into_bytes();
        dbg_line(pc, &line);

        // DST-change warning after time adjustment.
        if tm.tm_isdst != -1 {
            let t = t4 as libc::time_t;
            let mut lmt = zero_tm();
            // SAFETY: localtime_r fills lmt on success.
            if !unsafe { libc::localtime_r(&t, &mut lmt) }.is_null() && tm.tm_isdst != lmt.tm_isdst
            {
                dbg_fstr(
                    pc,
                    "warning: daylight saving time changed after time adjustment\n",
                );
            }
        }
    }

    Some(result)
}

/// to_hour port.
fn to_hour(hours: i64, meridian: i64) -> Option<i32> {
    let h = match meridian {
        MER24 => {
            if (0..24).contains(&hours) {
                hours
            } else {
                return None;
            }
        }
        MERAM => {
            if 0 < hours && hours < 12 {
                hours
            } else if hours == 12 {
                0
            } else {
                return None;
            }
        }
        MERPM => {
            if 0 < hours && hours < 12 {
                hours + 12
            } else if hours == 12 {
                12
            } else {
                return None;
            }
        }
        _ => return None,
    };
    i32v(h)
}

// ------------------------------------------------------------------
// touch() engine.
// ------------------------------------------------------------------

pub const CH_ATIME: i32 = 1;
pub const CH_MTIME: i32 = 2;

const UTIME_OMIT_NSEC: i64 = (1 << 30) - 2;

pub struct TouchState {
    pub change_times: i32,
    pub no_create: bool,
    pub no_dereference: bool,
    pub amtime_now: bool,
    pub newtime: [Ts; 2],
}

fn ts_to_timespec(ts: &Ts) -> libc::timespec {
    libc::timespec {
        tv_sec: ts.sec as libc::time_t,
        tv_nsec: ts.nsec,
    }
}

/// fd_reopen(0, file, O_WRONLY|O_CREAT|O_NONBLOCK|O_NOCTTY, 0666).
fn fd_reopen(file: &[u8]) -> i32 {
    let c = match CString::new(file) {
        Ok(c) => c,
        Err(_) => {
            // NUL in name — can't happen from argv, but fail safe.
            unsafe { *libc::__errno_location() = libc::ENOENT };
            return -1;
        }
    };
    // SAFETY: valid C string; standard fd calls.
    unsafe {
        let fd = libc::open(
            c.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_NONBLOCK | libc::O_NOCTTY,
            0o666,
        );
        if fd <= 0 {
            return fd;
        }
        let fd2 = libc::dup2(fd, 0);
        let saved = *libc::__errno_location();
        libc::close(fd);
        *libc::__errno_location() = saved;
        fd2
    }
}

/// fdutimensat(fd, AT_FDCWD, file_opt, t, atflag) port.
fn fdutimensat(
    fd: i32,
    file_opt: Option<&[u8]>,
    t: Option<&[libc::timespec; 2]>,
    atflag: i32,
) -> i32 {
    let ts_ptr = t.map(|x| x.as_ptr()).unwrap_or(std::ptr::null());
    // SAFETY: fd valid or -1; file_opt valid C string or NULL; ts_ptr
    // NULL or two timespecs.
    unsafe {
        if fd >= 0 {
            let r = libc::futimens(fd, ts_ptr);
            if r == 0 || file_opt.is_none() {
                return r;
            }
            if *libc::__errno_location() != libc::ENOSYS {
                return r;
            }
        }
        match file_opt {
            Some(f) => {
                let c = match CString::new(f) {
                    Ok(c) => c,
                    Err(_) => {
                        *libc::__errno_location() = libc::ENOENT;
                        return -1;
                    }
                };
                libc::utimensat(libc::AT_FDCWD, c.as_ptr(), ts_ptr, atflag)
            }
            None => {
                *libc::__errno_location() = libc::EBADF;
                -1
            }
        }
    }
}

/// stat/lstat for -r reference times.
pub fn stat_times(file: &[u8], no_dereference: bool) -> Result<[Ts; 2], i32> {
    let c = CString::new(file).map_err(|_| libc::ENOENT)?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: st is a valid stat buffer.
    let r = unsafe {
        if no_dereference {
            libc::lstat(c.as_ptr(), &mut st)
        } else {
            libc::stat(c.as_ptr(), &mut st)
        }
    };
    if r != 0 {
        return Err(errno());
    }
    Ok([
        Ts {
            sec: st.st_atime as i64,
            nsec: st.st_atime_nsec as i64,
        },
        Ts {
            sec: st.st_mtime as i64,
            nsec: st.st_mtime_nsec as i64,
        },
    ])
}

/// Serializes touch_file calls: fd_reopen dup2()s onto the process-global
/// stdin fd and touch.c semantics close it afterwards, so concurrent
/// in-process callers would corrupt each other's fd table.
static TOUCH_FD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// touch(1) per-file operation.
pub fn touch_file(state: &mut TouchState, file: &[u8], prog: &[u8]) -> bool {
    let _fd_guard = TOUCH_FD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut fd: i32 = -1;
    let mut open_errno: i32 = 0;
    let file_is_dash = file == b"-";

    if file_is_dash {
        fd = 1; // STDOUT_FILENO
    } else if !(state.no_create || state.no_dereference) {
        fd = fd_reopen(file);
        if fd < 0 {
            open_errno = errno();
        }
    }

    // Build the times array with UTIME_OMIT on the unchanged stamp.
    let mut t_store = [
        ts_to_timespec(&state.newtime[0]),
        ts_to_timespec(&state.newtime[1]),
    ];
    if state.change_times != (CH_ATIME | CH_MTIME) {
        if state.change_times == CH_MTIME {
            t_store[0].tv_nsec = UTIME_OMIT_NSEC;
        } else {
            t_store[1].tv_nsec = UTIME_OMIT_NSEC;
        }
    }
    let t_arg: Option<&[libc::timespec; 2]> = if state.amtime_now {
        None
    } else {
        Some(&t_store)
    };

    let file_opt: Option<&[u8]> = if fd == 1 { None } else { Some(file) };
    let atflag = if state.no_dereference {
        libc::AT_SYMLINK_NOFOLLOW
    } else {
        0
    };
    let utime_errno = {
        let r = fdutimensat(fd, file_opt, t_arg, atflag);
        if r == 0 {
            0
        } else {
            errno()
        }
    };

    if fd == 0 {
        // fd_reopen placed the file on stdin; close like touch.c.
        // SAFETY: close(0).
        if unsafe { libc::close(0) } != 0 {
            let mut msg = b"failed to close ".to_vec();
            msg.extend_from_slice(&quoteaf(file));
            error_line(prog, errno(), &msg);
            return false;
        }
    } else if fd == 1 && utime_errno == libc::EBADF && state.no_create {
        return true;
    }

    if utime_errno != 0 {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let is_dir_via_einval = open_errno == libc::EINVAL && {
            if let Ok(c) = CString::new(file) {
                // SAFETY: valid pointers.
                let r = unsafe { libc::stat(c.as_ptr(), &mut st) };
                r == 0 && st.st_mode & libc::S_IFMT == libc::S_IFDIR
            } else {
                false
            }
        };
        if open_errno != 0 && !(open_errno == libc::EISDIR || is_dir_via_einval) {
            let mut msg = b"cannot touch ".to_vec();
            msg.extend_from_slice(&quoteaf(file));
            error_line(prog, open_errno, &msg);
        } else {
            if state.no_create && utime_errno == libc::ENOENT {
                return true;
            }
            let mut msg = b"setting times of ".to_vec();
            msg.extend_from_slice(&quoteaf(file));
            error_line(prog, utime_errno, &msg);
        }
        return false;
    }
    true
}

/// current_timespec() — CLOCK_REALTIME.
pub fn current_timespec() -> Ts {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: ts is a valid output pointer.
    unsafe {
        libc::clock_gettime(libc::CLOCK_REALTIME, &mut ts);
    }
    Ts {
        sec: ts.tv_sec,
        nsec: ts.tv_nsec,
    }
}

/// error(3)-style diagnostic: `prog: msg[: strerror]\n` on stderr.
pub fn error_line(prog: &[u8], errno_: i32, msg: &[u8]) {
    use std::io::Write;
    let mut out = prog.to_vec();
    out.extend_from_slice(b": ");
    out.extend_from_slice(msg);
    if errno_ != 0 {
        out.extend_from_slice(b": ");
        out.extend_from_slice(&errno_str(errno_));
    }
    out.push(b'\n');
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().write_all(&out);
    let _ = std::io::stderr().flush();
}

/// localtime(3) broken-down fields for diagnostics (obsolete-form
/// warning).  Returns (year+1900, mon 1-12, mday, hour, min, sec).
pub fn local_tm_fields(sec: i64) -> Option<(i64, i64, i64, i64, i64, i64)> {
    let mut tm = libc::tm {
        tm_sec: 0,
        tm_min: 0,
        tm_hour: 0,
        tm_mday: 0,
        tm_mon: 0,
        tm_year: 0,
        tm_wday: 0,
        tm_yday: 0,
        tm_isdst: 0,
        tm_gmtoff: 0,
        tm_zone: std::ptr::null_mut(),
    };
    let t = sec as libc::time_t;
    // SAFETY: localtime_r fills tm on success.
    let ok = unsafe { libc::localtime_r(&t, &mut tm) };
    if ok.is_null() {
        return None;
    }
    Some((
        i64::from(tm.tm_year) + 1900,
        i64::from(tm.tm_mon) + 1,
        i64::from(tm.tm_mday),
        i64::from(tm.tm_hour),
        i64::from(tm.tm_min),
        i64::from(tm.tm_sec),
    ))
}
