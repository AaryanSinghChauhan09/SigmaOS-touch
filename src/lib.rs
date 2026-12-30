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

/// universal_time_zone_table + time_zone_table merged.
fn zone_word(w: &[u8]) -> Option<Word> {
    const ZONES: &[(&[u8], i64, bool)] = &[
        (b"GMT", 0, false),
        (b"UT", 0, false),
        (b"UTC", 0, false),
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

/// lookup_word port.
fn lookup_word(raw: &[u8]) -> Option<Tk> {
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
    if let Some(z) = zone_word(w) {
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
        if let Some(z) = zone_word(&stripped) {
            return Some(Tk::Word(z));
        }
    }
    None
}

fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// yylex port.
fn lex(s: &[u8]) -> Option<Vec<Tk>> {
    let mut toks = Vec::new();
    let mut i = 0usize;
    let n = s.len();
    while i < n {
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
            let mut val: i64 = 0;
            while p < n && s[p].is_ascii_digit() {
                val = val
                    .saturating_mul(10)
                    .saturating_add(i64::from(s[p] - b'0'));
                p += 1;
            }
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
                    (-val.saturating_sub(1), BILLION - ns)
                } else if sign < 0 {
                    (-val, 0)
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
                let v = if sign < 0 { -val } else { val };
                toks.push(Tk::Num {
                    signed: sign != 0,
                    neg: sign < 0,
                    val: v,
                    digits,
                });
            }
            i = p;
            continue;
        }
        if c.is_ascii_alphabetic() {
            let start = i;
            while i < n && (s[i].is_ascii_alphabetic() || s[i] == b'.') {
                i += 1;
            }
            toks.push(lookup_word(&s[start..i])?);
            continue;
        }
        if c == b'(' {
            let mut depth = 0i32;
            loop {
                if i >= n {
                    return None;
                }
                let ch = s[i];
                i += 1;
                if ch == b'(' {
                    depth += 1;
                } else if ch == b')' {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
            }
            continue;
        }
        i += 1;
        match c {
            b'@' => toks.push(Tk::At),
            b':' => toks.push(Tk::Colon),
            b'/' => toks.push(Tk::Slash),
            b',' => toks.push(Tk::Comma),
            _ => toks.push(Tk::Other(c)),
        }
    }
    toks.push(Tk::End);
    Some(toks)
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
}

struct Parser<'a> {
    toks: &'a [Tk],
    pos: usize,
    pc: Pc,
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
            sv = sv.checked_mul(100)?;
        }
        let n_minutes = if mm < 0 {
            sv / 100 * 60 + sv % 100
        } else {
            let base = sv.checked_mul(60)?;
            if s.neg {
                base.checked_sub(mm)?
            } else {
                base.checked_add(mm)?
            }
        };
        if !(-24 * 60..=24 * 60).contains(&n_minutes) {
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
    fn time_item(&mut self) -> Option<()> {
        // Lookahead for meridian-terminated forms.
        let mut j = self.pos;
        let mut meridian_form = false;
        if let Tk::Num { signed: false, .. } = self.at(j) {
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
            return Some(());
        }
        self.iso_8601_time()?;
        self.pc.times_seen += 1;
        Some(())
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
        self.pc.month = 0i64.checked_sub(m.val)?;
        self.pc.day = 0i64.checked_sub(d.val)?;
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

    /// tUNUMBER tMONTH [tSNUMBER] — 'D Mon' / '17-JUN-1992'.
    fn date_num_month(&mut self) -> Option<()> {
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
        if let Tk::Num {
            signed: true,
            neg,
            val,
            digits,
        } = self.peek()
        {
            let y = TextInt { neg, val, digits };
            self.bump();
            self.pc.year_val = 0i64.checked_sub(y.val)?;
            self.pc.year_digits = y.digits;
        }
        self.pc.dates_seen += 1;
        Some(())
    }

    /// Slash dates: UNUM '/' UNUM ['/' UNUM].
    fn date_slash(&mut self) -> Option<()> {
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
                self.pc.year_val = first.val;
                self.pc.year_digits = first.digits;
                self.pc.month = second;
                self.pc.day = third.val;
            } else {
                // MM/DD/YY[YY]
                self.pc.month = first.val;
                self.pc.day = second;
                self.pc.year_val = third.val;
                self.pc.year_digits = third.digits;
            }
        } else {
            self.pc.month = first.val;
            self.pc.day = second;
        }
        self.pc.dates_seen += 1;
        Some(())
    }

    /// Month-name dates.
    fn date_month(&mut self) -> Option<()> {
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
                }
                self.pc.dates_seen += 1;
                Some(())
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
                self.pc.day = 0i64.checked_sub(d.val)?;
                self.pc.year_val = 0i64.checked_sub(y.val)?;
                self.pc.year_digits = y.digits;
                self.pc.dates_seen += 1;
                Some(())
            }
            _ => None,
        }
    }

    /// day productions.
    fn day_item(&mut self) -> Option<()> {
        match self.peek() {
            Tk::Word(Word::Wday(d)) => {
                self.bump();
                self.pc.day_number = d;
                self.pc.day_ordinal = 0;
                self.eat(Tk::Comma);
                self.pc.days_seen += 1;
                Some(())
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
                        self.pc.days_seen += 1;
                        Some(())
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
                        self.pc.days_seen += 1;
                        Some(())
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// relunit_snumber inner: tSNUMBER <unit>.
    fn relsnum_unit(&mut self) -> Option<Rel> {
        let val = match self.peek() {
            Tk::Num {
                signed: true, val, ..
            } => val,
            _ => return None,
        };
        if !matches!(self.at(1), Tk::Word(Word::Unit(_, _))) {
            return None;
        }
        self.bump();
        match self.bump() {
            Tk::Word(Word::Unit(kind, mult)) => {
                let v = val;
                let mut r = Rel::default();
                match kind {
                    UnitKind::Year => r.year = v,
                    UnitKind::Month => r.month = v,
                    UnitKind::Day => r.day = v * mult,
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
                if !matches!(self.at(1), Tk::Word(Word::Unit(_, _))) {
                    return None;
                }
                self.bump();
                match self.bump() {
                    Tk::Word(Word::Unit(kind, mult)) => {
                        let mut r = Rel::default();
                        match kind {
                            UnitKind::Year => r.year = o,
                            UnitKind::Month => r.month = o,
                            UnitKind::Day => r.day = o * mult,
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
                if !matches!(self.at(1), Tk::Word(Word::Unit(_, _))) {
                    return None;
                }
                self.bump();
                match self.bump() {
                    Tk::Word(Word::Unit(kind, mult)) => {
                        let mut r = Rel::default();
                        match kind {
                            UnitKind::Year => r.year = val,
                            UnitKind::Month => r.month = val,
                            UnitKind::Day => r.day = val * mult,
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
                signed: true,
                sec,
                nsec,
                ..
            } => {
                if !matches!(self.at(1), Tk::Word(Word::Unit(UnitKind::Second, _))) {
                    return None;
                }
                self.bump();
                self.bump();
                let r = Rel {
                    seconds: sec,
                    ns: nsec,
                    ..Rel::default()
                };
                Some(r)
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

    /// rel := relunit [tAGO] | dayshift
    fn rel_item(&mut self) -> Option<()> {
        if let Tk::Word(Word::DayShift(d)) = self.peek() {
            self.bump();
            self.pc.rel.day += d;
            self.pc.rels_seen += 1;
            return Some(());
        }
        let mut r = self.relunit()?;
        // relunit tAGO → apply factor -1 to THIS relunit only.
        match self.peek() {
            Tk::Word(Word::Ago) => {
                self.bump();
                r.year = -r.year;
                r.month = -r.month;
                r.day = -r.day;
                r.hour = -r.hour;
                r.minutes = -r.minutes;
                r.seconds = -r.seconds;
                r.ns = -r.ns;
            }
            Tk::Word(Word::Hence) => {
                self.bump();
            }
            _ => {}
        }
        self.pc.rel.year += r.year;
        self.pc.rel.month += r.month;
        self.pc.rel.day += r.day;
        self.pc.rel.hour += r.hour;
        self.pc.rel.minutes += r.minutes;
        self.pc.rel.seconds += r.seconds;
        self.pc.rel.ns += r.ns;
        self.pc.rels_seen += 1;
        Some(())
    }

    /// digits_to_date_time port.
    fn digits_to_date_time(&mut self, t: TextInt) {
        if self.pc.dates_seen != 0
            && self.pc.year_digits == 0
            && self.pc.rels_seen == 0
            && (self.pc.times_seen != 0 || 2 < t.digits)
        {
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
        self.pc.rel.year += r.year;
        self.pc.rel.month += r.month;
        self.pc.rel.day += r.day;
        self.pc.rel.hour += r.hour;
        self.pc.rel.minutes += r.minutes;
        self.pc.rel.seconds += r.seconds;
        self.pc.rel.ns += r.ns;
        self.pc.rels_seen += 1;
        Some(())
    }

    /// zone item.
    fn zone_item(&mut self) -> Option<()> {
        match self.peek() {
            Tk::Word(Word::Zone(val, is_dst)) => {
                let (val, is_dst) = (val, is_dst);
                self.bump();
                self.pc.time_zone = val + if is_dst { 3600 } else { 0 };
                self.pc.zones_seen += 1;
                match self.peek() {
                    // tZONE tDST → time_zone = $1 + 3600 (overwrite).
                    Tk::Word(Word::Dst) if !is_dst => {
                        self.bump();
                        self.pc.time_zone = val + 3600;
                    }
                    // tZONE tSNUMBER o_colon_minutes → hhmm + zone val.
                    Tk::Num { signed: true, .. } if !is_dst => {
                        let off = self.hhmm_zone()?;
                        self.pc.time_zone = off + val;
                    }
                    _ => {}
                }
                Some(())
            }
            Tk::Ttem => {
                self.bump();
                self.pc.time_zone = -7 * HOUR;
                self.pc.zones_seen += 1;
                // 'T' relunit_snumber
                if matches!(self.peek(), Tk::Num { signed: true, .. }) {
                    if let Some(r) = self.relsnum_unit() {
                        self.pc.rel.year += r.year;
                        self.pc.rel.month += r.month;
                        self.pc.rel.day += r.day;
                        self.pc.rel.hour += r.hour;
                        self.pc.rel.minutes += r.minutes;
                        self.pc.rel.seconds += r.seconds;
                        self.pc.rel.ns += r.ns;
                        self.pc.rels_seen += 1;
                    }
                }
                Some(())
            }
            _ => None,
        }
    }

    /// One grammar item.
    fn item(&mut self) -> Option<()> {
        let start = self.pos;

        // datetime: iso_8601_date 'T' iso_8601_time
        if matches!(self.at(0), Tk::Num { signed: false, .. })
            && matches!(self.at(1), Tk::Num { signed: true, .. })
            && matches!(self.at(2), Tk::Num { signed: true, .. })
            && matches!(self.at(3), Tk::Ttem)
        {
            if self.iso_8601_datetime().is_some() {
                return Some(());
            }
            self.pos = start;
        }

        match self.peek() {
            Tk::Word(Word::DayShift(_)) => self.rel_item(),
            Tk::Word(Word::Wday(_)) => self.day_item(),
            Tk::Word(Word::Ordinal(_)) => {
                if self.day_item().is_some() {
                    Some(())
                } else {
                    self.pos = start;
                    self.rel_item()
                }
            }
            Tk::Word(Word::Month(_)) => self.date_month(),
            Tk::Word(Word::Zone(_, _)) | Tk::Ttem => self.zone_item(),
            Tk::Word(Word::Unit(_, _)) => self.rel_item(),
            Tk::Jtem => {
                self.bump();
                self.pc.j_zones += 1;
                Some(())
            }
            Tk::Num { signed: false, .. } => match self.at(1) {
                Tk::Colon => self.time_item(),
                Tk::Slash => self.date_slash(),
                Tk::Word(Word::Month(_)) => self.date_num_month(),
                Tk::Word(Word::Wday(_)) => self.day_item(),
                Tk::Word(Word::Meridian(_)) => self.time_item(),
                Tk::Num { signed: true, .. } => {
                    if matches!(self.at(2), Tk::Num { signed: true, .. }) {
                        if self.iso_8601_date().is_some() {
                            self.pc.dates_seen += 1;
                            return Some(());
                        }
                        self.pos = start;
                    }
                    if self.hybrid_item().is_some() {
                        return Some(());
                    }
                    self.pos = start;
                    self.number_item()
                }
                Tk::Word(Word::Unit(_, _)) => self.rel_item(),
                _ => {
                    if self.hybrid_item().is_some() {
                        return Some(());
                    }
                    self.pos = start;
                    self.number_item()
                }
            },
            Tk::Num { signed: true, .. } => self.rel_item(),
            Tk::Dec { .. } => self.rel_item(),
            _ => None,
        }
    }

    fn parse_items(&mut self) -> Option<()> {
        while self.peek() != Tk::End {
            self.item()?;
        }
        Some(())
    }
}

/// mktime_ok port.
fn mktime_ok(tm0: &Tm0, tm1: &Tm0) -> bool {
    tm0.year == tm1.year
        && tm0.mon == tm1.mon
        && tm0.mday == tm1.mday
        && tm0.hour == tm1.hour
        && tm0.min == tm1.min
        && tm0.sec == tm1.sec
}

/// to_tm_year port.
fn to_tm_year(val: i64, digits: usize) -> Option<i32> {
    let mut year = val;
    if 0 <= year && digits == 2 {
        year += if year < 69 { 2000 } else { 1900 };
    }
    let tm_year = year.checked_sub(1900)?;
    if tm_year < i64::from(i32::MIN) || tm_year > i64::from(i32::MAX) {
        return None;
    }
    Some(tm_year as i32)
}

fn i32v(v: i64) -> Option<i32> {
    if v < i64::from(i32::MIN) || v > i64::from(i32::MAX) {
        None
    } else {
        Some(v as i32)
    }
}

/// timegm(3): epoch for broken-down UTC fields.
fn timegm_fields(f: &Tm0) -> i64 {
    // Tm0 uses libc tm convention: year is years since 1900, mon is 0-based.
    let cal_year = i64::from(f.year) + 1900;
    let mon = i64::from(f.mon) + 1;
    let y = if mon <= 2 { cal_year - 1 } else { cal_year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (mon + 9).rem_euclid(12);
    let doy = (153 * mp + 2) / 5 + i64::from(f.mday) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    days * 86400 + i64::from(f.hour) * 3600 + i64::from(f.min) * 60 + i64::from(f.sec)
}

/// Weekday (0=Sunday) of a calendar date — days-from-civil; epoch
/// 1970-01-01 was Thursday (4).
fn wday_of(y: i32, m: i32, d: i32) -> i64 {
    let yi = if m <= 2 {
        i64::from(y) - 1
    } else {
        i64::from(y)
    };
    let era = if yi >= 0 { yi } else { yi - 399 } / 400;
    let yoe = yi - era * 400;
    let mp = (i64::from(m) + 9).rem_euclid(12);
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    (days + 4).rem_euclid(7)
}

/// Parse a -d date string relative to `base`.
pub fn parse_datetime(s: &[u8], base: &Ts) -> Option<Ts> {
    let input: &[u8] = if s.is_empty() { b"0" } else { s };

    // Optional TZ="..." prefix — applied via setenv around the whole
    // parse (mktime/localtime consult TZ dynamically).
    let mut tz_val: Option<String> = None;
    let mut p = input;
    if p.len() >= 4 && &p[..4] == b"TZ=\"" {
        let mut j = 4;
        let mut val = Vec::new();
        let mut ok = false;
        while j < p.len() {
            let c = p[j];
            if c == b'\\' && j + 1 < p.len() && (p[j + 1] == b'\\' || p[j + 1] == b'"') {
                val.push(p[j + 1]);
                j += 2;
                continue;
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
            while k < p.len() && is_space(p[k]) {
                k += 1;
            }
            if let Ok(v) = String::from_utf8(val) {
                tz_val = Some(v);
                p = &p[k..];
            }
        }
    }

    // Save process TZ so a TZ="..." prefix can be applied around the
    // whole parse and then restored (gnulib uses a private timezone;
    // mutating the process env is the closest faithful equivalent).
    let saved_tz: Option<Option<String>> = if let Some(tz) = &tz_val {
        // SAFETY: getenv returns a valid C string or NULL.
        let old = unsafe {
            let p = libc::getenv(c"TZ".as_ptr());
            if p.is_null() {
                None
            } else {
                Some(std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned())
            }
        };
        let c = CString::new(tz.as_bytes()).ok()?;
        // SAFETY: setenv/tzset; single-threaded tool.
        unsafe {
            libc::setenv(c"TZ".as_ptr(), c.as_ptr(), 1);
            libc::tzset();
        }
        Some(old)
    } else {
        None
    };

    let result = parse_datetime_inner(p, base);

    if let Some(old) = saved_tz {
        // SAFETY: restore prior TZ state.
        unsafe {
            match old {
                Some(v) => {
                    if let Ok(c) = CString::new(v) {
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
    result
}

/// Inner parse (no TZ handling) — split so the TZ wrapper can
/// save/restore the environment around it.
fn parse_datetime_inner(s: &[u8], base: &Ts) -> Option<Ts> {
    let toks = lex(s)?;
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
    };
    seed_pc(&mut pc, base);

    let mut parser = Parser {
        toks: &toks,
        pos: 0,
        pc,
    };

    // '@' timespec must be the entire spec.
    if parser.peek() == Tk::At {
        parser.bump();
        let ts = parser.seconds()?;
        if parser.peek() != Tk::End {
            return None;
        }
        return Some(ts);
    }

    parser.parse_items()?;

    let cats = parser.pc.times_seen
        | parser.pc.dates_seen
        | parser.pc.days_seen
        | (parser.pc.j_zones + parser.pc.zones_seen);
    if cats > 1 {
        return None;
    }

    finish(&mut parser.pc)
}

/// Seed pc broken-down fields from base (localtime of base.sec).
fn seed_pc(pc: &mut Pc, base: &Ts) {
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
}

/// Final assembly — parse_datetime_body tail.
fn finish(pc: &mut Pc) -> Option<Ts> {
    if pc.timespec_seen {
        return Some(pc.timespec);
    }

    let mut tm = Tm0 {
        sec: i32v(pc.sec)?,
        min: i32v(pc.minutes)?,
        hour: i32v(pc.hour)?,
        mday: i32v(pc.day)?,
        mon: i32v(pc.month.checked_sub(1)?)?,
        year: to_tm_year(pc.year_val, pc.year_digits)?,
    };

    let start_ns =
        if pc.times_seen != 0 || (pc.rels_seen != 0 && pc.dates_seen == 0 && pc.days_seen == 0) {
            let h = to_hour(pc.hour, pc.meridian)?;
            tm.hour = h;
            tm.min = i32v(pc.minutes)?;
            tm.sec = i32v(pc.sec)?;
            pc.nsec
        } else {
            tm.hour = 0;
            tm.min = 0;
            tm.sec = 0;
            0
        };

    // tm_isdst: -1 when any of dates/days/times seen, else base's.
    let isdst = if (pc.dates_seen | pc.days_seen | pc.times_seen) != 0 {
        -1
    } else {
        pc.base_isdst
    };

    let (t0, mut cur) = mktime_fields_isdst(&tm, isdst)?;
    if !mktime_ok(&tm, &cur) {
        return None;
    }
    let mut start = t0;

    // Weekday adjustment.
    if pc.days_seen != 0 && pc.dates_seen == 0 {
        let wday = wday_of(cur.year + 1900, cur.mon + 1, cur.mday);
        let mut day_ordinal = pc.day_ordinal;
        if 0 < pc.day_ordinal && wday != pc.day_number {
            day_ordinal -= 1;
        }
        let dayincr = day_ordinal
            .checked_mul(7)?
            .checked_add((pc.day_number - wday + 7).rem_euclid(7))?;
        cur.mday = cur.mday.checked_add(i32v(dayincr)?)?;
        let (t1, tm2) = mktime_fields_isdst(&cur, -1)?;
        start = t1;
        cur = tm2;
    }

    // Relative year/month/day.
    if pc.rel.year != 0 || pc.rel.month != 0 || pc.rel.day != 0 {
        cur.year = cur.year.checked_add(i32v(pc.rel.year)?)?;
        cur.mon = cur.mon.checked_add(i32v(pc.rel.month)?)?;
        cur.mday = cur.mday.checked_add(i32v(pc.rel.day)?)?;
        cur.hour = tm.hour;
        cur.min = tm.min;
        cur.sec = tm.sec;
        let (t1, tm2) = mktime_fields_isdst(&cur, -1)?;
        start = t1;
        cur = tm2;
    }

    // Zone adjustment.
    if pc.zones_seen != 0 {
        let utcoff = timegm_fields(&cur) - start;
        start = start.checked_sub(pc.time_zone.checked_sub(utcoff)?)?;
    }

    // Relative h/m/s/ns.
    let sum_ns = start_ns + pc.rel.ns;
    let normalized_ns = sum_ns.rem_euclid(BILLION);
    let d4 = (sum_ns - normalized_ns) / BILLION;
    let d1 = pc.rel.hour.checked_mul(3600)?;
    let t1 = start.checked_add(d1)?;
    let d2 = pc.rel.minutes.checked_mul(60)?;
    let t2 = t1.checked_add(d2)?;
    let t3 = t2.checked_add(pc.rel.seconds)?;
    let t4 = t3.checked_add(d4)?;

    Some(Ts {
        sec: t4,
        nsec: normalized_ns,
    })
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

/// touch(1) per-file operation.
pub fn touch_file(state: &mut TouchState, file: &[u8], prog: &[u8]) -> bool {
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
