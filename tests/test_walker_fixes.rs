// Regression tests for walker bugs: hard links under `-s`, `-L` cycles,
// symlinks under `-L -f`, overlapping roots and so on.
#![cfg(target_family = "unix")]

use assert_cmd::cargo_bin_cmd;
use serde_json::Value;
use std::fs;
use std::path::Path;
use tempfile::TempDir;

// Runs dust in `cwd` and returns (stdout, stderr).
fn run_in(cwd: &Path, args: &[&str]) -> (String, String) {
    let mut cmd = cargo_bin_cmd!("dust");
    let out = cmd
        .current_dir(cwd)
        .args(["-P", "-c"])
        .args(args)
        .timeout(std::time::Duration::from_secs(30))
        .output()
        .unwrap();
    assert!(out.status.success(), "dust {:?} failed: {:?}", args, out);
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn run_json(cwd: &Path, args: &[&str]) -> Value {
    let mut all = vec!["-j"];
    all.extend_from_slice(args);
    let (stdout, _) = run_in(cwd, &all);
    serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("bad json {e}: {stdout}"))
}

// Finds the node called `name` anywhere in the JSON tree.
fn find<'a>(v: &'a Value, name: &str) -> Option<&'a Value> {
    if v["name"] == name {
        return Some(v);
    }
    v["children"].as_array()?.iter().find_map(|c| find(c, name))
}

fn size_of(v: &Value, name: &str) -> String {
    find(v, name).unwrap_or_else(|| panic!("{name} not in {v}"))["size"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn test_apparent_size_counts_hard_links_once() {
    let dir = TempDir::new().unwrap();
    let hl = dir.path().join("HL");
    fs::create_dir(&hl).unwrap();
    fs::write(hl.join("a"), vec![7u8; 100_000]).unwrap();
    fs::hard_link(hl.join("a"), hl.join("b")).unwrap();
    let dir_size = fs::metadata(&hl).unwrap().len();

    let v = run_json(dir.path(), &["-s", "-o", "b", "HL"]);
    // Like `du -sb`: the inode counted once, plus the directory itself.
    assert_eq!(size_of(&v, "HL"), format!("{}B", 100_000 + dir_size));
    let kids = v["children"].as_array().unwrap();
    assert_eq!(kids.len(), 1, "only one of the links is kept: {v}");
}

#[test]
fn test_filetime_before_epoch_is_not_mirrored() {
    use std::time::{Duration, SystemTime};
    let dir = TempDir::new().unwrap();
    let m = dir.path().join("M");
    fs::create_dir(&m).unwrap();
    let old = m.join("old");
    fs::write(&old, "x").unwrap();
    // 1960-01-01T00:00:00Z
    let t = SystemTime::UNIX_EPOCH - Duration::from_secs(315_619_200);
    fs::File::options()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(t)
        .unwrap();

    let v = run_json(dir.path(), &["-m", "m", "M"]);
    let shown = size_of(&v, "M/old");
    // Clamped to the epoch (1969-12-31 in timezones west of UTC), not 1979.
    assert!(
        shown.starts_with("1970-01-01") || shown.starts_with("1969-12-31"),
        "got {shown}"
    );
}

#[test]
fn test_filecount_follow_links_counts_linked_file_once() {
    let dir = TempDir::new().unwrap();
    let l = dir.path().join("L");
    fs::create_dir(&l).unwrap();
    fs::write(l.join("real"), "a").unwrap();
    std::os::unix::fs::symlink("real", l.join("lnk")).unwrap();

    let v = run_json(dir.path(), &["-f", "-L", "L"]);
    assert_eq!(size_of(&v, "L"), "1", "{v}");
    // The link and its target are one file: only one of them is kept.
    let kids = v["children"].as_array().unwrap();
    assert_eq!(kids.len(), 1, "{v}");
    assert_eq!(kids[0]["size"], "1", "{v}");
}

#[test]
fn test_filecount_file_root_counts_one() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("somefile"), "a").unwrap();
    let v = run_json(dir.path(), &["-f", "somefile"]);
    assert_eq!(size_of(&v, "somefile"), "1", "{v}");
}

#[test]
fn test_follow_links_skips_loops() {
    let dir = TempDir::new().unwrap();
    // Two links to `.`: without loop detection this never finishes.
    let lp2 = dir.path().join("LP2");
    fs::create_dir(&lp2).unwrap();
    fs::write(lp2.join("f"), "x").unwrap();
    std::os::unix::fs::symlink(".", lp2.join("s1")).unwrap();
    std::os::unix::fs::symlink(".", lp2.join("s2")).unwrap();
    // A loop through two directories.
    let a = dir.path().join("A");
    let b = dir.path().join("B");
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    fs::write(b.join("g"), "y").unwrap();
    std::os::unix::fs::symlink("../B", a.join("toB")).unwrap();
    std::os::unix::fs::symlink("../A", b.join("toA")).unwrap();

    let (stdout, stderr) = run_in(dir.path(), &["-L", "-f", "-j", "LP2"]);
    assert!(stderr.is_empty(), "loops are skipped silently: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(size_of(&v, "LP2"), "1", "{v}");
    assert_eq!(v["children"].as_array().unwrap().len(), 1, "{v}");

    let (stdout, stderr) = run_in(dir.path(), &["-L", "-f", "-j", "A"]);
    assert!(stderr.is_empty(), "loops are skipped silently: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    // A -> toB (= B, holding g) -> toA (= A, a loop: skipped).
    assert_eq!(size_of(&v, "A"), "1", "{v}");
    assert_eq!(size_of(&v, "A/toB/g"), "1", "{v}");
    assert!(find(&v, "A/toB/toA").is_none(), "{v}");
}

#[test]
fn test_follow_links_self_link_no_bogus_error() {
    let dir = TempDir::new().unwrap();
    let lp = dir.path().join("LP");
    fs::create_dir(&lp).unwrap();
    fs::write(lp.join("f"), "x").unwrap();
    std::os::unix::fs::symlink(".", lp.join("self")).unwrap();
    let (stdout, stderr) = run_in(dir.path(), &["-L", "LP"]);
    assert!(stderr.is_empty(), "{stderr}");
    assert!(!stdout.contains("No such file"), "{stdout}");
    assert!(!stdout.contains("self"), "{stdout}");
}

#[test]
fn test_overlapping_roots_spelled_differently() {
    let dir = TempDir::new().unwrap();
    let a = dir.path().join("A");
    fs::create_dir_all(a.join("sub")).unwrap();
    fs::write(a.join("sub").join("f"), vec![1u8; 100_000]).unwrap();

    let alone = run_json(&a, &["-s", "-o", "b", "."]);
    for args in [[".", "sub"], ["sub", "."]] {
        let mut all = vec!["-s", "-o", "b"];
        all.extend_from_slice(&args);
        let v = run_json(&a, &all);
        // One root, `.`, not two roots and a double-counted total.
        assert_eq!(v["name"], ".", "{args:?}: {v}");
        assert_eq!(v["size"], alone["size"], "{args:?}: {v}");
    }
}

#[test]
fn test_header_names_only_scanned_roots() {
    let dir = TempDir::new().unwrap();
    let a = dir.path().join("A");
    fs::create_dir_all(a.join("sub")).unwrap();
    fs::write(a.join("sub").join("f"), vec![1u8; 10_000]).unwrap();

    let (out, _) = run_in(&a, &[".", "sub"]);
    let header = out.lines().next().unwrap();
    // `sub` is inside `.`, so only `.` is scanned and named.
    assert!(header.starts_with("path . "), "{header}");
}
