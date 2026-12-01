//! The command-line behavior Ciel relies on.

use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_cielr");

#[test]
fn version_prints_name_and_version() {
    let out = Command::new(BIN).arg("--version").output().unwrap();
    assert!(out.status.success());
    let expected = format!("cielr {}\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(String::from_utf8(out.stdout).unwrap(), expected);
}
