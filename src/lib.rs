//! touch — change file access/modification times.
#![forbid(unsafe_code)]

use rustix::fs::{futimens, Timestamps};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Which timestamps to update.
#[derive(Debug, Clone)]
pub struct TouchOpts {
    pub access: bool,
    pub modify: bool,
    pub no_create: bool,
    pub ref_file: Option<String>,
    /// Explicit time (seconds since epoch) for both stamps when set.
    pub explicit: Option<i64>,
}

impl Default for TouchOpts {
    fn default() -> Self {
        Self {
            access: true,
            modify: true,
            no_create: false,
            ref_file: None,
            explicit: None,
        }
    }
}

fn times_for(opts: &TouchOpts, _path: &Path) -> io::Result<Timestamps> {
    if let Some(t) = opts.explicit {
        let ts = rustix::fs::Timespec {
            tv_sec: t,
            tv_nsec: 0,
        };
        return Ok(Timestamps {
            last_access: ts,
            last_modification: ts,
        });
    }
    if let Some(r) = &opts.ref_file {
        let md = fs::metadata(r)?;
        let ts = rustix::fs::Timespec {
            tv_sec: md.atime(),
            tv_nsec: md.atime_nsec(),
        };
        let mt = rustix::fs::Timespec {
            tv_sec: md.mtime(),
            tv_nsec: md.mtime_nsec(),
        };
        return Ok(Timestamps {
            last_access: ts,
            last_modification: mt,
        });
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let ts = rustix::fs::Timespec {
        tv_sec: now,
        tv_nsec: 0,
    };
    Ok(Timestamps {
        last_access: ts,
        last_modification: ts,
    })
}

/// Touch one path; creates empty file unless no_create.
/// Returns true if the file was created.
pub fn touch(path: &str, opts: &TouchOpts) -> io::Result<bool> {
    let p = Path::new(path);
    let mut created = false;
    if !p.exists() {
        if opts.no_create {
            return Ok(false);
        }
        File::create(p)?;
        created = true;
    }
    // open to get fd for futimens (works on symlinks' targets; -h not supported)
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(p)
        .or_else(|_| File::open(p))?;
    let times = times_for(opts, p)?;
    futimens(&f, &times).map_err(io::Error::from)?;
    Ok(created)
}

/// Parse POSIX `-t` format [[CC]YY]MMDDhhmm[.ss] to epoch seconds (UTC approx via libc-free civil algorithm).
pub fn parse_posix_time(s: &str) -> Option<i64> {
    let (main, frac) = match s.split_once('.') {
        Some((a, b)) => (a, b),
        None => (s, ""),
    };
    if main.len() < 8 || main.len() > 12 || !main.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let num = |a: usize, b: usize| main[a..b].parse::<i64>().ok();
    let (year, month, day, hour, min, sec) = if main.len() == 12 {
        (
            num(0, 4)?,
            num(4, 6)?,
            num(6, 8)?,
            num(8, 10)?,
            num(10, 12)?,
            frac.parse::<i64>().unwrap_or(0),
        )
    } else if main.len() == 10 {
        // YYMMDDhhmm
        let yy = num(0, 2)?;
        let year = if yy < 69 { 2000 + yy } else { 1900 + yy };
        (
            year,
            num(2, 4)?,
            num(4, 6)?,
            num(6, 8)?,
            num(8, 10)?,
            frac.parse::<i64>().unwrap_or(0),
        )
    } else if main.len() == 8 {
        // MMDDhhmm — current year
        let year = current_year();
        (
            year,
            num(0, 2)?,
            num(2, 4)?,
            num(4, 6)?,
            num(6, 8)?,
            frac.parse::<i64>().unwrap_or(0),
        )
    } else {
        return None;
    };
    // days-from-civil (Howard Hinnant algorithm)
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + hour * 3600 + min * 60 + sec)
}

/// Ensure a path exists for utimensat fallback (not used currently).
#[allow(dead_code)]
fn _unused(_: &CString) {}

/// Current UTC year via days-from-epoch civil conversion.
fn current_year() -> i64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86400);
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    yoe + era * 400
}
