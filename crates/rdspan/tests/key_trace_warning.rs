//! The key trace password warning reaches stderr exactly once when `RDSPAN_KEY_TRACE=1`, with
//! `RUST_LOG` unset, and never without it. `/migrate` exits before GTK starts, so no display is
//! needed.

use std::process::Command;

fn run(trace: Option<&str>) -> String {
    let mut c = Command::new(env!("CARGO_BIN_EXE_rdspan"));
    c.arg("/migrate")
        .env_remove("RUST_LOG")
        .env_remove("RDSPAN_KEY_TRACE");
    if let Some(v) = trace {
        c.env("RDSPAN_KEY_TRACE", v);
    }
    let out = c.output().expect("run rdspan");
    assert!(out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn warning_printed_once_when_on() {
    let err = run(Some("1"));
    assert_eq!(
        err.matches("RDSPAN_KEY_TRACE is on").count(),
        1,
        "stderr: {err}"
    );
}

#[test]
fn nothing_printed_when_off() {
    for v in [None, Some("0"), Some("")] {
        let err = run(v);
        assert!(!err.contains("RDSPAN_KEY_TRACE"), "stderr: {err}");
    }
}
