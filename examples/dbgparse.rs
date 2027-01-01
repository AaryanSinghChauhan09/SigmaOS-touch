//! Differential-test harness for parse_datetime_ex's --debug
//! transcript: prints the transcript to stderr (like gnulib's
//! dbg_* output) and the resulting epoch to stdout.

use sigmaos_touch::{current_timespec, parse_datetime_ex};
use std::io::Write;

fn main() {
    let input = std::env::args_os()
        .nth(1)
        .map(|s| {
            use std::os::unix::ffi::OsStringExt;
            s.into_vec()
        })
        .unwrap_or_default();
    let base = current_timespec();
    let r = parse_datetime_ex(&input, &base, true);
    std::io::stderr().write_all(&r.transcript).unwrap();
    match r.ts {
        Some(ts) => {
            println!("{} . {}", ts.sec, ts.nsec);
            std::process::exit(0);
        }
        None => std::process::exit(1),
    }
}
