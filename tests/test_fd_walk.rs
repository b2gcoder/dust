// The Linux walker lists directories through open fds and keeps some of them
// open for subdirectories to open from. These check it stays within a tight
// RLIMIT_NOFILE, copes with running out of fds, and handles names that
// aren't UTF-8.
#![cfg(target_os = "linux")]

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

// Runs dust in `cwd` with the soft fd limit set to `nofile` (if given).
fn run_dust(cwd: &Path, nofile: Option<u32>, args: &[&str]) -> Output {
    let limit = nofile.map_or(String::new(), |n| format!("ulimit -n {n} && "));
    Command::new("sh")
        .current_dir(cwd)
        .arg("-c")
        .arg(format!("{limit}exec \"$0\" \"$@\""))
        .arg(env!("CARGO_BIN_EXE_dust"))
        .args(["-P", "-c"])
        .args(args)
        .output()
        .unwrap()
}

// DEPTH nested directories, each with sibling directories holding a file
// and a file of its own, so every level has subdirectories pending while the
// walk is deeper down, whatever order the entries are listed in.
fn deep_tree(depth: usize) -> TempDir {
    let tmp = TempDir::new().unwrap();
    let mut path = tmp.path().join("t");
    for i in 0..depth {
        for side in ["a", "m", "z"] {
            fs::create_dir_all(path.join(side)).unwrap();
            fs::write(path.join(side).join("f"), vec![1u8; 100 + i]).unwrap();
        }
        fs::write(path.join("file"), vec![2u8; 200 + i]).unwrap();
        path.push("d");
    }
    fs::create_dir(&path).unwrap();
    tmp
}

#[test]
fn test_deep_tree_within_tight_fd_limit() {
    const DEPTH: usize = 300;
    let tmp = deep_tree(DEPTH);
    let args = ["-j", "-s", "-o", "b", "-d", "400", "t"];
    let free = run_dust(tmp.path(), None, &args);
    assert!(free.status.success(), "{free:?}");
    assert!(free.stderr.is_empty(), "{free:?}");

    // Far fewer fds than levels: fds kept for subdirectories must not pile
    // up along the path. 16 threads may each have a directory open at once.
    for (threads, nofile) in [("16", 64), ("1", 24)] {
        let mut limited_args = vec!["-T", threads];
        limited_args.extend(args);
        let limited = run_dust(tmp.path(), Some(nofile), &limited_args);
        assert!(limited.status.success(), "{limited:?}");
        assert!(
            limited.stderr.is_empty(),
            "-T {threads}: {}",
            String::from_utf8_lossy(&limited.stderr)
        );
        assert_eq!(free.stdout, limited.stdout, "-T {threads}");
    }
}

#[test]
fn test_out_of_fds_does_not_fail_the_walk() {
    let tmp = deep_tree(50);
    // Only a few fds to spare: opens hit EMFILE. The walk must still finish
    // and report the error like any other, not panic or hang.
    for nofile in [4, 5, 6, 8] {
        let out = run_dust(tmp.path(), Some(nofile), &["-d", "0", "t"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "nofile={nofile}: {out:?}");
        assert!(!stderr.contains("panicked"), "nofile={nofile}: {stderr}");
        for line in stderr.lines() {
            assert!(
                line.contains("Too many open files"),
                "nofile={nofile}: {stderr}"
            );
        }
    }

    // Single-threaded, one fd held at a time is enough for the whole tree.
    let args = ["-j", "-s", "-o", "b", "-d", "60", "-T", "1", "t"];
    let free = run_dust(tmp.path(), None, &args);
    let tight = run_dust(tmp.path(), Some(8), &args);
    assert!(tight.status.success(), "{tight:?}");
    assert!(tight.stderr.is_empty(), "{tight:?}");
    assert_eq!(free.stdout, tight.stdout);
}

#[test]
fn test_non_utf8_names_are_walked() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join(OsStr::from_bytes(b"d\xff"));
    fs::create_dir_all(dir.join(OsStr::from_bytes(b"sub\xfe"))).unwrap();
    fs::write(dir.join(OsStr::from_bytes(b"f\x80")), vec![0u8; 1000]).unwrap();
    fs::write(
        dir.join(OsStr::from_bytes(b"sub\xfe/g\x81")),
        vec![0u8; 2345],
    )
    .unwrap();

    let out = run_dust(tmp.path(), None, &["-j", "-s", "-o", "b", "-f", "."]);
    assert!(out.status.success(), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    // Both files counted, through the non-UTF-8 directories.
    assert_eq!(v["size"], "2", "{v}");

    let out = run_dust(tmp.path(), None, &["-j", "-s", "-o", "b", "."]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let sub = &v["children"][0]["children"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"].as_str().unwrap().contains("sub"))
        .unwrap()
        .clone();
    let dir_size = fs::symlink_metadata(dir.join(OsStr::from_bytes(b"sub\xfe")))
        .unwrap()
        .len();
    assert_eq!(sub["size"], format!("{}B", 2345 + dir_size), "{v}");
}
