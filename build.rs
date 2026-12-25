//! Puts the functions cielR runs next to each other in the Linux binary, which it ships for. Linux
//! maps the binary in pieces of 64 KiB, so a thread then holds a third of the pages. See
//! `scripts/layout/layout.py`. `src/code.rs` reads what the symbol `cielr_sessions_end` is behind.

use std::path::Path;
use std::{env, fs};

const ORDER: &str = "scripts/layout/order.txt";
/// The line of the list behind the functions that a session runs.
const SESSIONS_END: &str = "# What another processor runs in their place.";

fn main() {
    println!("cargo::rerun-if-changed={ORDER}");
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("musl") {
        return;
    }
    // Code that LLVM thinks rarely runs is in a section with a prefix. Assembly has 1 section for
    // each file, `.text`, and most of what is linked of it runs too.
    let order = fs::read_to_string(ORDER).expect("the order is readable");
    assert!(order.contains(SESSIONS_END), "{ORDER} has other groups");
    let functions: String = order
        .lines()
        .filter_map(|line| match line {
            SESSIONS_END => Some("cielr_sessions_end = .;\n".to_owned()),
            title if title.starts_with('#') => None,
            name => Some(format!("*(.text.{name} .text.unlikely.{name})\n")),
        })
        .collect();
    let script = Path::new(&env::var_os("OUT_DIR").expect("cargo sets it")).join("order.ld");
    fs::write(
        &script,
        format!("SECTIONS {{ .text.hot : {{\n{functions}*(.text)\n}} }} INSERT BEFORE .text;\n"),
    )
    .expect("the linker script is writable");
    println!("cargo::rustc-link-arg-bins=-Wl,-T,{}", script.display());
}
