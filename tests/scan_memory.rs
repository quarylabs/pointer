#[cfg(target_os = "linux")]
#[test]
fn computed_scan_returns_an_error_when_concat_exhausts_the_worker_budget() {
    let dir = tempfile::tempdir().unwrap();
    // Force the text buffer, rather than the row headers, to exceed the worker limit.
    let text = "x".repeat(16 * 1024);
    std::fs::write(
        dir.path().join("projection.test"),
        format!(
            "statement ok\nCREATE TABLE src AS SELECT i FROM range(20000) t(i);\n\n\
             statement ok\nCREATE TABLE dst AS SELECT concat('{text}', i) FROM src;\n"
        ),
    )
    .unwrap();
    let output = std::process::Command::new("prlimit")
        .env("MALLOC_ARENA_MAX", "2")
        .args(["--as=268435456", "--cpu=2", "--core=0", "--"])
        .arg(env!("CARGO_BIN_EXE_score"))
        .arg("--worker")
        .arg(dir.path().join("projection.test"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let report = String::from_utf8(output.stdout).unwrap();
    assert!(
        report.contains("1\t2\trecord 2: not enough memory for projection"),
        "{report}"
    );
}
