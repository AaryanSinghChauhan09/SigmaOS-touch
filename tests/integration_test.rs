// SPDX-License-Identifier: GPL-3.0-or-later
//! AAA tests for the SigmaOS touch port: posixtime, parse_datetime
//! subset, posix2_version, and the touch_file engine.
use pretty_assertions::assert_eq;
use sigmaos_touch::{
    current_timespec, parse_datetime, posix2_version, posixtime, stat_times, touch_file,
    TouchState, Ts, CH_ATIME, CH_MTIME, PDS_CENTURY, PDS_LEADING_YEAR, PDS_PRE_2000, PDS_SECONDS,
    PDS_TRAILING_YEAR,
};
use std::fs;
use std::os::unix::ffi::OsStrExt;

fn tmpdir(tag: &str) -> std::path::PathBuf {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let d = std::env::temp_dir().join(format!("sigtouch-{}-{}-{}", tag, std::process::id(), n));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn state_now() -> TouchState {
    let now = current_timespec();
    TouchState {
        change_times: CH_ATIME | CH_MTIME,
        no_create: false,
        no_dereference: false,
        amtime_now: true,
        newtime: [now, now],
    }
}

// ---------- posixtime (posixtm.c port) ----------

#[test]
fn posixtime_leading_year() {
    // Arrange/Act/Assert: [[CC]YY]MMDDhhmm[.ss], local time.
    let bits = PDS_LEADING_YEAR | PDS_CENTURY | PDS_SECONDS;
    assert!(posixtime(b"202401021530.25", bits).is_some());
    assert!(posixtime(b"01010000", bits).is_some());
    assert!(posixtime(b"9912312359", bits).is_some());
    assert_eq!(posixtime(b"202402301200", bits), None);
    assert_eq!(posixtime(b"2024-01-02", bits), None);
}

#[test]
fn posixtime_trailing_year_obsolete() {
    // MMDDhhmm[YY] with PDS_TRAILING_YEAR|PDS_PRE_2000.
    let bits = PDS_TRAILING_YEAR | PDS_PRE_2000;
    assert!(posixtime(b"01010000", bits).is_some());
    assert!(posixtime(b"0101000069", bits).is_some());
    // 2-digit years 00-68 rejected under PDS_PRE_2000.
    assert_eq!(posixtime(b"0101000005", bits), None);
}

// ---------- parse_datetime subset ----------

#[test]
fn parse_datetime_iso_and_relative() {
    let base = Ts {
        sec: 1_700_000_000,
        nsec: 0,
    };
    // ISO date + time.
    let ts = parse_datetime(b"2024-01-02 15:30:25", &base).unwrap();
    assert!(ts.sec > 0);
    // @epoch.
    let ts = parse_datetime(b"@1700000000.5", &base).unwrap();
    assert_eq!(ts.sec, 1_700_000_000);
    assert_eq!(ts.nsec, 500_000_000);
    // Relative day shift.
    let ts = parse_datetime(b"tomorrow", &base).unwrap();
    assert!(ts.sec > base.sec);
    // Invalid input rejected.
    assert_eq!(parse_datetime(b"bogus", &base), None);
    assert_eq!(parse_datetime(b"2024-02-30", &base), None);
}

#[test]
fn parse_datetime_meridian_and_zone() {
    let base = Ts {
        sec: 1_700_000_000,
        nsec: 0,
    };
    let a = parse_datetime(b"3pm", &base).unwrap();
    let b = parse_datetime(b"15:00", &base).unwrap();
    // Same wall-clock fields → same epoch (modulo date rollover none).
    assert_eq!(a.sec, b.sec);
    assert!(parse_datetime(b"25:00", &base).is_none());
}

// ---------- posix2_version ----------

#[test]
fn posix2_version_default_and_env() {
    // Default (env unset in test env or invalid → 200809).
    let v = posix2_version();
    assert!(v >= 200112);
}

// ---------- touch_file engine ----------

#[test]
fn touch_creates_and_sets_times() {
    // Arrange
    let d = tmpdir("create");
    let f = d.join("newfile");
    let mut st = state_now();
    st.newtime = [
        Ts {
            sec: 1_600_000_000,
            nsec: 0,
        },
        Ts {
            sec: 1_600_000_001,
            nsec: 0,
        },
    ];
    st.amtime_now = false;
    // Act
    let ok = touch_file(&mut st, f.as_os_str().as_bytes(), b"touch");
    // Assert
    assert!(ok);
    assert!(f.exists());
    let times = stat_times(f.as_os_str().as_bytes(), false).unwrap();
    assert_eq!(times[0].sec, 1_600_000_000);
    assert_eq!(times[1].sec, 1_600_000_001);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn touch_no_create_missing_is_silent_ok() {
    // Arrange
    let d = tmpdir("nocreate");
    let f = d.join("absent");
    let mut st = state_now();
    st.no_create = true;
    // Act
    let ok = touch_file(&mut st, f.as_os_str().as_bytes(), b"touch");
    // Assert
    assert!(ok);
    assert!(!f.exists());
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn touch_atime_only_uses_omit() {
    // Arrange: only atime changes; mtime must stay untouched.
    let d = tmpdir("atime");
    let f = d.join("f");
    fs::write(&f, b"x").unwrap();
    let before = stat_times(f.as_os_str().as_bytes(), false).unwrap();
    let mut st = state_now();
    st.change_times = CH_ATIME;
    st.amtime_now = false;
    st.newtime = [
        Ts {
            sec: 1_500_000_000,
            nsec: 0,
        },
        Ts::default(),
    ];
    // Act
    let ok = touch_file(&mut st, f.as_os_str().as_bytes(), b"touch");
    // Assert
    assert!(ok);
    let after = stat_times(f.as_os_str().as_bytes(), false).unwrap();
    assert_eq!(after[0].sec, 1_500_000_000);
    assert_eq!(after[1].sec, before[1].sec);
    let _ = fs::remove_dir_all(&d);
}
