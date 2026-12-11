#![forbid(unsafe_code)]
use sigmaos_touch::{parse_posix_time, touch, TouchOpts};
use std::env;
use std::io::{self, Write};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "--version") {
        println!("Usage: touch [OPTION]... FILE...\n\nChange file timestamps to now, or to a reference file / explicit time.\n\n  -a            change only access time\n  -c            do not create files\n  -d STRING     parse STRING and use it as the timestamp\n  -m            change only modification time\n  -r FILE       use FILE's times instead of current time\n  -t STAMP      use [[CC]YY]MMDDhhmm[.ss] instead of current time\n      --help        display this help and exit\n      --version     output version information and exit");
        return ExitCode::SUCCESS;
    }
    let mut o = TouchOpts::default();
    let mut files: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        match a.as_str() {
            "-a" => {
                o.access = true;
                o.modify = false;
            }
            "-m" => {
                o.modify = true;
                o.access = false;
            }
            "-c" => o.no_create = true,
            "-r" | "--reference" => {
                i += 1;
                if i < args.len() {
                    o.ref_file = Some(args[i].clone());
                }
            }
            "-t" => {
                i += 1;
                if i < args.len() {
                    match parse_posix_time(&args[i]) {
                        Some(t) => o.explicit = Some(t),
                        None => {
                            eprintln!("touch: invalid date format '{}'", args[i]);
                            return ExitCode::from(1);
                        }
                    }
                }
            }
            "-d" | "--date" => {
                i += 1;
                if i < args.len() {
                    // accept epoch seconds or "@N" or parse_posix_time
                    let v = args[i].trim_start_matches('@');
                    if let Ok(t) = v.parse::<i64>() {
                        o.explicit = Some(t);
                    } else if let Some(t) = parse_posix_time(v) {
                        o.explicit = Some(t);
                    } else {
                        eprintln!("touch: invalid date format '{}'", args[i]);
                        return ExitCode::from(1);
                    }
                }
            }
            s if s.starts_with("--reference=") => o.ref_file = Some(s[12..].to_string()),
            s if s.starts_with("--date=") => {
                let v = &s[7..];
                if let Ok(t) = v.trim_start_matches('@').parse::<i64>() {
                    o.explicit = Some(t);
                } else {
                    eprintln!("touch: invalid date format '{v}'");
                    return ExitCode::from(1);
                }
            }
            s if s.starts_with('-') && s.len() > 1 => {
                let mut ok = true;
                for c in s[1..].chars() {
                    match c {
                        'a' => {
                            o.access = true;
                            o.modify = false;
                        }
                        'm' => {
                            o.modify = true;
                            o.access = false;
                        }
                        'c' => o.no_create = true,
                        _ => ok = false,
                    }
                }
                if !ok {
                    eprintln!("touch: invalid option -- '{}'", &s[1..2]);
                    eprintln!("Try 'touch --help' for more information.");
                    return ExitCode::from(1);
                }
            }
            _ => files.push(a.clone()),
        }
        i += 1;
    }
    if files.is_empty() {
        eprintln!("touch: missing operand");
        eprintln!("Try 'touch --help' for more information.");
        return ExitCode::from(1);
    }
    let mut status = ExitCode::SUCCESS;
    for f in &files {
        match touch(f, &o) {
            Ok(_) => {}
            Err(e) => {
                let _ = writeln!(io::stderr(), "touch: cannot touch '{f}': {e}");
                status = ExitCode::from(1);
            }
        }
    }
    status
}
