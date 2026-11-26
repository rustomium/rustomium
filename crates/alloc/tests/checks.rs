//! The debug checks (`--features checks`) turn misuse into an abort with a
//! message. Each case runs in a child process (this test binary, re-run
//! with `ALLOC_CHECKS_CASE` set), since the abort kills the process.

#![cfg(feature = "checks")]
#![allow(unsafe_code, clippy::undocumented_unsafe_blocks)]

use std::alloc::{GlobalAlloc, Layout};
use std::process::Command;

use rustomium_alloc::RustomiumAlloc;

const A: RustomiumAlloc = RustomiumAlloc;

/// Runs `case` in a child process; returns its stderr (the child must fail).
fn child(case: &str) -> String {
    let exe = std::env::current_exe().unwrap();
    let out = Command::new(exe)
        .args(["--exact", "misuse_child", "--nocapture", "--test-threads=1"])
        .env("ALLOC_CHECKS_CASE", case)
        .output()
        .unwrap();
    assert!(!out.status.success(), "{case}: the child did not abort");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The child side: performs the misuse named by `ALLOC_CHECKS_CASE`.
#[test]
fn misuse_child() {
    let Ok(case) = std::env::var("ALLOC_CHECKS_CASE") else {
        return;
    };
    let small = Layout::from_size_align(40, 8).unwrap();
    let huge = Layout::from_size_align(1_000_000, 8).unwrap();
    unsafe {
        match case.as_str() {
            "double-free" => {
                let p = A.alloc(small);
                A.dealloc(p, small);
                A.dealloc(p, small);
            }
            "double-free-huge" => {
                // Keep the mapping cached (not unmapped) so the second free
                // reads a freed header.
                let p = A.alloc(huge);
                A.dealloc(p, huge);
                A.dealloc(p, huge);
            }
            "double-free-large" => {
                let large = Layout::from_size_align(100_000, 8).unwrap();
                let p = A.alloc(large);
                A.dealloc(p, large);
                A.dealloc(p, large);
            }
            "overflow" => {
                let p = A.alloc(small);
                p.add(40).write(1);
                A.dealloc(p, small);
            }
            "overflow-huge" => {
                let p = A.alloc(huge);
                p.add(1_000_000).write(1);
                A.dealloc(p, huge);
            }
            "write-after-free" => {
                let p = A.alloc(small);
                A.dealloc(p, small);
                p.add(20).write(1);
                // The next allocation of the class takes the block back.
                let _ = A.alloc(small);
            }
            "interior-free" => {
                let p = A.alloc(small);
                A.dealloc(p.add(16), Layout::from_size_align(8, 8).unwrap());
            }
            "foreign-free" => {
                let mut x = [0u8; 64];
                A.dealloc(x.as_mut_ptr(), small);
            }
            _ => panic!("unknown case"),
        }
    }
    unreachable!("{case} was not detected");
}

#[test]
fn misuse_aborts_with_a_message() {
    if std::env::var("ALLOC_CHECKS_CASE").is_ok() {
        return;
    }
    for (case, msg) in [
        ("double-free", "double free"),
        ("double-free-huge", "double free of a huge block"),
        ("double-free-large", "double free"),
        ("overflow", "heap buffer overflow"),
        ("overflow-huge", "heap buffer overflow"),
        ("write-after-free", "write after free"),
        ("interior-free", "not the start of a block"),
    ] {
        let err = child(case);
        assert!(err.contains(msg), "{case}: expected {msg:?} in {err:?}");
    }
    // A pointer outside our memory either reads a wrong kind byte (a
    // message) or faults; either way the process dies.
    let _ = child("foreign-free");
}
