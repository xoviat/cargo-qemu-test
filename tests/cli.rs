use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_cargo-qtest")
}

#[test]
fn help_shows_show_output_and_trailing_harness_args() {
    let out = Command::new(bin()).arg("--help").output().unwrap();
    assert!(out.status.success());
    let help = String::from_utf8_lossy(&out.stdout);

    // gh-18: the flag and its --nocapture alias are advertised.
    assert!(help.contains("--show-output"), "help output:\n{help}");
    assert!(help.contains("--nocapture"), "help output:\n{help}");

    // gh-19: the footer documents harness args after `--`, with a
    // positional-filter example that distinguishes them from `--test`
    // (which selects the Cargo target to build).
    assert!(help.contains("libtest-mimic"), "help output:\n{help}");
    assert!(help.contains("my_test_name"), "help output:\n{help}");
    assert!(help.contains("integration-test"), "help output:\n{help}");
}
