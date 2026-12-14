//! Large stack frames (`docs/design-optjit.md` §20.9): a frame of many
//! pages must be probed, or its prologue moves the stack pointer past the
//! guard page and the first store faults. The backtracking allocator keeps
//! baseline frames small, so the test forces regalloc2's single-pass
//! allocator (`OXJS_JIT_REGALLOC=single_pass`), which gives the function
//! below a frame of many pages. The allocator is chosen when a JIT's
//! code generator is made, from the environment, so the script runs in a
//! child process (this test binary, running the ignored test
//! `large_frame_child`); a fault kills the child, not the test run.
//! Without the probes the child faults in release builds (checked); a
//! debug build's interpreter commits enough stack beforehand to hide it.

use super::eval;

/// `n` locals, each computed, compared and conditionally stored, then a
/// sum of every seventh: about 15 baseline instructions per local.
fn many_locals(n: usize, calls: usize) -> String {
    let mut s = String::from("function big(o) {\n");
    for i in 0..n {
        s.push_str(&format!(
            "  let v{i} = o.a + {i};\n  if (v{i} > {}) o.b = v{i};\n",
            i * 3
        ));
    }
    let sum: Vec<String> = (0..n).step_by(7).map(|i| format!("v{i}")).collect();
    s.push_str(&format!("  return {};\n}}\n", sum.join(" + ")));
    s.push_str(
        &"let s = 0; for (let k = 0; k < CALLS; k++) s += big({ a: k, b: 0 }); s"
            .replace("CALLS", &calls.to_string()),
    );
    s
}

#[test]
#[ignore = "run by large_frames_are_probed in a child process"]
fn large_frame_child() {
    // Compiled in the background, as in the browser (a compilation on this
    // thread would commit its stack deeply before the call), after enough
    // calls for a function of this size to tier up.
    let src = many_locals(300, 60000);
    let mut interp = super::new_vm();
    let want = eval(&mut interp, &src);
    let mut vm = super::new_vm();
    let jit = std::rc::Rc::new(crate::Jit::new().expect("JIT supported on this host"));
    jit.set_background(true);
    vm.set_jit(Some(jit.clone() as std::rc::Rc<dyn crate::JitBackend>), 1);
    let got = eval(&mut vm, &src);
    assert_eq!(got, want);
    let st = jit.stats();
    assert!(st.instructions > 4000 && st.ready > 0, "compiled: {st:?}");
    println!("LARGE_FRAME_OK {got}");
}

#[test]
fn large_frames_are_probed() {
    let exe = std::env::current_exe().expect("the test binary");
    let out = std::process::Command::new(exe)
        .args([
            "--exact",
            "tests::frames::large_frame_child",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("OXJS_JIT_REGALLOC", "single_pass")
        .output()
        .expect("the child runs");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("LARGE_FRAME_OK"),
        "child: {:?}\n{stdout}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}
