// SPDX-License-Identifier: GPL-3.0-or-later
//! CLI for the SigmaOS `touch` port — faithful to GNU coreutils touch:
//! getopt_long "acd:fhmr:t:" (permuting, unique-prefix long options),
//! -a/-c/-d/-f/-h/-m/-r/-t/--time option effects, --time=WORD argmatch,
//! POSIX obsolete MMDDhhmm[YY] operand form, verbatim argv[0]
//! diagnostics, GNU-exact --help/--version with translation note.
#![forbid(unsafe_code)]

use sigmaos_touch::{
    current_timespec, error_line, lc_messages_is_en, local_tm_fields, parse_datetime,
    posix2_version, posixtime, quote_locale, quoteaf, stat_times, touch_file, TouchState, Ts,
    CH_ATIME, CH_MTIME, PDS_CENTURY, PDS_LEADING_YEAR, PDS_PRE_2000, PDS_SECONDS,
    PDS_TRAILING_YEAR,
};
use std::env;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::process::ExitCode;

/// program_name — basename of argv[0] (error() prefix).
fn prog() -> Vec<u8> {
    prog_full()
        .iter()
        .rposition(|&c| c == b'/')
        .map(|p| prog_full()[p + 1..].to_vec())
        .unwrap_or_else(prog_full)
}

/// program_invocation_name — argv[0] verbatim (usage/Try lines).
fn prog_full() -> Vec<u8> {
    env::args_os()
        .next()
        .map(|s| s.as_bytes().to_vec())
        .unwrap_or_else(|| b"touch".to_vec())
}

fn stderr_write(b: &[u8]) {
    let _ = std::io::stderr().write_all(b);
}
fn stdout_write(b: &[u8]) {
    let _ = std::io::stdout().write_all(b);
}

const HELP: &str = r#"Usage: %s [OPTION]... FILE...
Update the access and modification times of each FILE to the current time.

A FILE argument that does not exist is created empty, unless -c or -h
is supplied.

A FILE argument string of - is handled specially and causes touch to
change the times of the file associated with standard output.

Mandatory arguments to long options are mandatory for short options too.
  -a                     change only the access time
  -c, --no-create        do not create any files
  -d, --date=STRING      parse STRING and use it instead of current time
  -f                     (ignored)
  -h, --no-dereference   affect each symbolic link instead of any referenced
                         file (useful only on systems that can change the
                         timestamps of a symlink)
  -m                     change only the modification time
  -r, --reference=FILE   use this file's times instead of current time
  -t [[CC]YY]MMDDhhmm[.ss]  use specified time instead of current time,
                         with a date-time format that differs from -d's
      --time=WORD        specify which time to change:
                           access time (-a): 'access', 'atime', 'use';
                           modification time (-m): 'modify', 'mtime'
      --help        display this help and exit
      --version     output version information and exit

GNU coreutils online help: <https://www.gnu.org/software/coreutils/>
Full documentation <https://www.gnu.org/software/coreutils/touch>
or available locally via: info '(coreutils) touch invocation'
"#;

const TRANSLATION_BUGS: &str =
    "Report translation bugs to <https://translationproject.org/team/>\n";

fn version_text() -> Vec<u8> {
    "touch (GNU coreutils) 9.7\n\
Copyright (C) 2025 Free Software Foundation, Inc.\n\
License GPLv3+: GNU GPL version 3 or later <https://gnu.org/licenses/gpl.html>.\n\
This is free software: you are free to change and redistribute it.\n\
There is NO WARRANTY, to the extent permitted by law.\n\
\n\
Written by Paul Rubin, Arnold Robbins, Jim Kingdon,\n\
David MacKenzie, and Randy Smith.\n"
        .as_bytes()
        .to_vec()
}

fn usage_success() -> ! {
    let p = prog_full();
    let mut out = Vec::new();
    let mut rest = HELP.as_bytes();
    while let Some(i) = rest.windows(2).position(|w| w == b"%s") {
        out.extend_from_slice(&rest[..i]);
        out.extend_from_slice(&p);
        rest = &rest[i + 2..];
    }
    out.extend_from_slice(rest);
    if !lc_messages_is_en() {
        let marker = b"\nFull documentation";
        if let Some(i) = out.windows(marker.len()).position(|w| w == marker) {
            let tail: Vec<u8> = out.split_off(i + 1);
            out.extend_from_slice(TRANSLATION_BUGS.as_bytes());
            out.extend_from_slice(&tail);
        } else {
            out.extend_from_slice(TRANSLATION_BUGS.as_bytes());
        }
    }
    stdout_write(&out);
    std::process::exit(0);
}

fn try_help() -> ! {
    let mut m = b"Try '".to_vec();
    m.extend_from_slice(&prog_full());
    m.extend_from_slice(b" --help' for more information.\n");
    stderr_write(&m);
    std::process::exit(1);
}

fn usage_error(msg: &[u8]) -> ! {
    let mut m = prog_full();
    m.extend_from_slice(b": ");
    m.extend_from_slice(msg);
    m.push(b'\n');
    stderr_write(&m);
    try_help();
}

/// argmatch for --time=WORD (XARGMATCH).
fn time_argmatch(word: &[u8], pr: &[u8]) -> i32 {
    const TABLE: &[(&[u8], i32)] = &[
        (b"atime", CH_ATIME),
        (b"access", CH_ATIME),
        (b"use", CH_ATIME),
        (b"mtime", CH_MTIME),
        (b"modify", CH_MTIME),
    ];
    let q = |s: &[u8]| quote_locale(s);
    let valid_block = {
        let mut v = b"Valid arguments are:\n  - ".to_vec();
        v.extend_from_slice(&q(b"atime"));
        v.extend_from_slice(b", ");
        v.extend_from_slice(&q(b"access"));
        v.extend_from_slice(b", ");
        v.extend_from_slice(&q(b"use"));
        v.extend_from_slice(b"\n  - ");
        v.extend_from_slice(&q(b"mtime"));
        v.extend_from_slice(b", ");
        v.extend_from_slice(&q(b"modify"));
        v.extend_from_slice(b"\n");
        v
    };
    // Exact match.
    for (name, code) in TABLE {
        if word == *name {
            return *code;
        }
    }
    // Unique-prefix match (argmatch ignores a leading prefix only when
    // it matches exactly one valid arg OR all matches yield the same
    // value? GNU argmatch: ambiguous iff >1 distinct matching strings
    // that map to different values? — verified probes: '--time=a'
    // works (only 'atime' starts with 'a'... 'access' also! yet it
    // worked → argmatch treats same-value matches as non-ambiguous).
    let hits: Vec<(&[u8], i32)> = TABLE
        .iter()
        .filter(|(n, _)| n.len() > word.len() && n.starts_with(word))
        .copied()
        .collect();
    let distinct: Vec<i32> = {
        let mut v: Vec<i32> = hits.iter().map(|h| h.1).collect();
        v.sort_unstable();
        v.dedup();
        v
    };
    if distinct.len() == 1 && !hits.is_empty() {
        return distinct[0];
    }
    let mut m = pr.to_vec();
    m.extend_from_slice(b": ");
    if hits.is_empty() {
        m.extend_from_slice(b"invalid argument ");
        m.extend_from_slice(&q(word));
    } else {
        m.extend_from_slice(b"ambiguous argument ");
        m.extend_from_slice(&q(word));
    }
    m.extend_from_slice(b" for ");
    m.extend_from_slice(&q(b"--time"));
    m.push(b'\n');
    m.extend_from_slice(&valid_block);
    stderr_write(&m);
    try_help();
}

struct LongOpt {
    name: &'static [u8],
    code: i32,
    has_arg: bool,
}

const TIME_OPT: i32 = 1000;

// Order matches touch.c long_options[].
const LONGOPTS: &[LongOpt] = &[
    LongOpt {
        name: b"time",
        code: TIME_OPT,
        has_arg: true,
    },
    LongOpt {
        name: b"no-create",
        code: b'c' as i32,
        has_arg: false,
    },
    LongOpt {
        name: b"date",
        code: b'd' as i32,
        has_arg: true,
    },
    LongOpt {
        name: b"reference",
        code: b'r' as i32,
        has_arg: true,
    },
    LongOpt {
        name: b"no-dereference",
        code: b'h' as i32,
        has_arg: false,
    },
    LongOpt {
        name: b"help",
        code: -2,
        has_arg: false,
    },
    LongOpt {
        name: b"version",
        code: -3,
        has_arg: false,
    },
];

/// invalid date format diagnostic + exit, matching
/// error(EXIT_FAILURE, 0, "invalid date format %s", quote(s)).
fn invalid_date(s: &[u8]) -> ! {
    let pr = prog();
    let mut m = b"invalid date format ".to_vec();
    m.extend_from_slice(&quote_locale(s));
    error_line(&pr, 0, &m);
    std::process::exit(1);
}

fn main() -> ExitCode {
    let pr = prog();
    let args: Vec<Vec<u8>> = env::args_os()
        .skip(1)
        .map(|s| s.as_bytes().to_vec())
        .collect();

    let mut change_times: i32 = 0;
    let mut no_create = false;
    let mut no_dereference = false;
    let mut flex_date: Option<Vec<u8>> = None;
    let mut use_ref = false;
    let mut ref_file: Option<Vec<u8>> = None;
    // -t sets newtime + date_set immediately.
    let mut newtime = [Ts { sec: 0, nsec: 0 }; 2];
    let mut date_set = false;
    let mut operands: Vec<Vec<u8>> = Vec::new();

    // ---- getopt_long "acd:fhmr:t:" (permuting) ----
    let posix = env::var_os("POSIXLY_CORRECT").is_some();
    let mut options = true;
    let mut i = 0usize;
    while i < args.len() {
        let a = &args[i];
        if options && a.as_slice() == b"--" {
            options = false;
        } else if options && a.len() > 2 && a[0] == b'-' && a[1] == b'-' {
            let body = &a[2..];
            let eq = body.iter().position(|&b| b == b'=');
            let (name, inline_arg) = match eq {
                Some(p) => (&body[..p], Some(&body[p + 1..])),
                None => (body, None),
            };
            if name.is_empty() {
                usage_error(b"unrecognized option '--'");
            }
            let mut found: Option<&LongOpt> = LONGOPTS.iter().find(|o| o.name == name);
            if found.is_none() {
                let matches: Vec<&LongOpt> = LONGOPTS
                    .iter()
                    .filter(|o| o.name.len() > name.len() && o.name.starts_with(name))
                    .collect();
                if matches.len() == 1 {
                    found = Some(matches[0]);
                } else if matches.len() > 1 {
                    let mut msg = b"option '--".to_vec();
                    msg.extend_from_slice(body);
                    msg.extend_from_slice(b"' is ambiguous; possibilities:");
                    for m in &matches {
                        msg.extend_from_slice(b" '--");
                        msg.extend_from_slice(m.name);
                        msg.push(b'\'');
                    }
                    usage_error(&msg);
                }
            }
            let lo = match found {
                Some(lo) => lo,
                None => {
                    let mut msg = b"unrecognized option '--".to_vec();
                    msg.extend_from_slice(body);
                    msg.push(b'\'');
                    usage_error(&msg);
                }
            };
            if lo.has_arg {
                let arg: Vec<u8> = match inline_arg {
                    Some(v) => v.to_vec(),
                    None => {
                        i += 1;
                        if i >= args.len() {
                            let mut msg = b"option '--".to_vec();
                            msg.extend_from_slice(lo.name);
                            msg.extend_from_slice(b"' requires an argument");
                            usage_error(&msg);
                        }
                        args[i].clone()
                    }
                };
                match lo.code {
                    c if c == TIME_OPT => {
                        change_times |= time_argmatch(&arg, &pr);
                    }
                    c if c == b'd' as i32 => flex_date = Some(arg),
                    c if c == b'r' as i32 => {
                        use_ref = true;
                        ref_file = Some(arg);
                    }
                    _ => unreachable!(),
                }
            } else {
                if inline_arg.is_some() {
                    let mut msg = b"option '--".to_vec();
                    msg.extend_from_slice(lo.name);
                    msg.extend_from_slice(b"' doesn't allow an argument");
                    usage_error(&msg);
                }
                match lo.code {
                    c if c == b'c' as i32 => no_create = true,
                    c if c == b'h' as i32 => no_dereference = true,
                    -2 => usage_success(),
                    -3 => {
                        stdout_write(&version_text());
                        std::process::exit(0);
                    }
                    _ => unreachable!(),
                }
            }
        } else if options && a.len() > 1 && a[0] == b'-' {
            let mut j = 1usize;
            while j < a.len() {
                let c = a[j];
                match c {
                    b'a' | b'c' | b'f' | b'h' | b'm' => {
                        match c {
                            b'a' => change_times |= CH_ATIME,
                            b'm' => change_times |= CH_MTIME,
                            b'c' => no_create = true,
                            b'h' => no_dereference = true,
                            b'f' => {}
                            _ => unreachable!(),
                        }
                        j += 1;
                    }
                    b'd' | b'r' | b't' => {
                        let arg: Vec<u8> = if j + 1 < a.len() {
                            let v = a[j + 1..].to_vec();
                            j = a.len();
                            v
                        } else {
                            j = a.len();
                            i += 1;
                            if i >= args.len() {
                                let mut msg = b"option requires an argument -- '".to_vec();
                                msg.push(c);
                                msg.push(b'\'');
                                usage_error(&msg);
                            }
                            args[i].clone()
                        };
                        match c {
                            b'd' => flex_date = Some(arg),
                            b'r' => {
                                use_ref = true;
                                ref_file = Some(arg);
                            }
                            b't' => {
                                match posixtime(&arg, PDS_LEADING_YEAR | PDS_CENTURY | PDS_SECONDS)
                                {
                                    Some(sec) => {
                                        newtime[0] = Ts { sec, nsec: 0 };
                                        newtime[1] = newtime[0];
                                        date_set = true;
                                    }
                                    None => invalid_date(&arg),
                                }
                            }
                            _ => unreachable!(),
                        }
                    }
                    _ => {
                        let mut msg = b"invalid option -- '".to_vec();
                        msg.push(c);
                        msg.push(b'\'');
                        usage_error(&msg);
                    }
                }
            }
        } else {
            operands.push(a.clone());
            if posix {
                options = false;
            }
        }
        i += 1;
    }

    if change_times == 0 {
        change_times = CH_ATIME | CH_MTIME;
    }

    if date_set && (use_ref || flex_date.is_some()) {
        let mut m = pr.clone();
        m.extend_from_slice(b": cannot specify times from more than one source\n");
        stderr_write(&m);
        try_help();
    }

    // date_relative() helper closure.
    let date_relative = |flex: &[u8], now: Ts| -> Ts {
        match parse_datetime(flex, &now) {
            Some(ts) => ts,
            None => invalid_date(flex),
        }
    };

    if use_ref {
        let rf = ref_file.as_ref().unwrap();
        match stat_times(rf, no_dereference) {
            Ok(times) => {
                newtime[0] = times[0];
                newtime[1] = times[1];
                date_set = true;
                if let Some(flex) = &flex_date {
                    if change_times & CH_ATIME != 0 {
                        newtime[0] = date_relative(flex, newtime[0]);
                    }
                    if change_times & CH_MTIME != 0 {
                        newtime[1] = date_relative(flex, newtime[1]);
                    }
                }
            }
            Err(e) => {
                let mut m = b"failed to get attributes of ".to_vec();
                m.extend_from_slice(&quoteaf(rf));
                error_line(&pr, e, &m);
                std::process::exit(1);
            }
        }
    } else if let Some(flex) = &flex_date {
        let now = current_timespec();
        newtime[0] = date_relative(flex, now);
        newtime[1] = newtime[0];
        date_set = true;

        // "-d now" treated as absent when touching both stamps.
        if change_times == (CH_ATIME | CH_MTIME)
            && newtime[0].sec == now.sec
            && newtime[0].nsec == now.nsec
        {
            let mut notnow = now;
            notnow.sec ^= 1;
            let notnow1 = date_relative(flex, notnow);
            if notnow1.sec == notnow.sec && notnow1.nsec == notnow.nsec {
                date_set = false;
            }
        }
    }

    // Obsolete 'MMDDhhmm[YY]' operand form.
    let mut files = operands;
    if !date_set
        && files.len() >= 2
        && posix2_version() < 200112
        && posixtime(&files[0], PDS_TRAILING_YEAR | PDS_PRE_2000)
            .map(|sec| {
                newtime[0] = Ts { sec, nsec: 0 };
                newtime[1] = newtime[0];
                date_set = true;
                sec
            })
            .is_some()
    {
        if env::var_os("POSIXLY_CORRECT").is_none() {
            if let Some((yr, mo, dy, hh, mm, ss)) = local_tm_fields(newtime[0].sec) {
                let mut m = pr.clone();
                m.extend_from_slice(b": warning: 'touch ");
                m.extend_from_slice(&files[0]);
                m.extend_from_slice(b"' is obsolete; use 'touch -t ");
                m.extend_from_slice(
                    format!("{:04}{:02}{:02}{:02}{:02}.{:02}'\n", yr, mo, dy, hh, mm, ss)
                        .as_bytes(),
                );
                stderr_write(&m);
            }
        }
        files.remove(0);
    }

    let mut amtime_now = false;
    if !date_set {
        if change_times == (CH_ATIME | CH_MTIME) {
            amtime_now = true;
        } else {
            const UTIME_NOW: i64 = (1 << 30) - 1;
            newtime[0].nsec = UTIME_NOW;
            newtime[1].nsec = UTIME_NOW;
        }
    }

    if files.is_empty() {
        let mut m = pr.clone();
        m.extend_from_slice(b": missing file operand\nTry '");
        m.extend_from_slice(&prog_full());
        m.extend_from_slice(b" --help' for more information.\n");
        stderr_write(&m);
        return ExitCode::from(1);
    }

    let mut state = TouchState {
        change_times,
        no_create,
        no_dereference,
        amtime_now,
        newtime,
    };

    let mut ok = true;
    for f in &files {
        if !touch_file(&mut state, f, &pr) {
            ok = false;
        }
    }
    ExitCode::from(if ok { 0 } else { 1 })
}
