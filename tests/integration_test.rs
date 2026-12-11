use pretty_assertions::assert_eq;
use sigmaos_touch::{parse_posix_time, touch, TouchOpts};
use std::fs;

#[test]
fn creates_missing_file() {
    let p = std::env::temp_dir().join(format!("sigtouch-{}", std::process::id()));
    let _ = fs::remove_file(&p);
    touch(p.to_str().unwrap(), &TouchOpts::default()).unwrap();
    assert!(p.exists());
    let _ = fs::remove_file(&p);
}

#[test]
fn no_create_skips_missing() {
    let p = std::env::temp_dir().join(format!("sigtouchnc-{}", std::process::id()));
    let _ = fs::remove_file(&p);
    let o = TouchOpts {
        no_create: true,
        ..Default::default()
    };
    touch(p.to_str().unwrap(), &o).unwrap();
    assert!(!p.exists());
}

#[test]
fn explicit_time_sets_mtime() {
    let p = std::env::temp_dir().join(format!("sigtoucht-{}", std::process::id()));
    fs::write(&p, b"x").unwrap();
    let o = TouchOpts {
        explicit: Some(1_600_000_000),
        ..Default::default()
    };
    touch(p.to_str().unwrap(), &o).unwrap();
    let md = fs::metadata(&p).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(md.mtime(), 1_600_000_000);
    }
    let _ = fs::remove_file(&p);
}

#[test]
fn posix_time_parse() {
    assert_eq!(parse_posix_time("202001020304.05"), Some(1577934245));
    assert_eq!(parse_posix_time("7001010000"), Some(0)); // 1970-01-01 00:00
    assert_eq!(parse_posix_time("bad"), None);
}
