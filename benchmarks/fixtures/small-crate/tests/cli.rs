#[test]
fn prints_integer_mean() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_small-crate"))
        .args(["3", "4", "7"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"4\n");
}
