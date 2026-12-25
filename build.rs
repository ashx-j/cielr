//! Puts the functions cielR runs next to each other in the Linux binary, which it ships for. Linux
//! maps the binary in pieces of 64 KiB, so a thread then holds a third of the pages. See
//! `scripts/layout/layout.py`.

use std::path::Path;
use std::{env, fs};

const ORDER: &str = "scripts/layout/order.txt";

fn main() {
    println!("cargo::rerun-if-changed={ORDER}");
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("musl") {
        return;
    }
    let order = fs::read_to_string(ORDER).expect("the order is readable");
    let (tables, functions): (Vec<&str>, Vec<&str>) = order
        .lines()
        .filter(|line| !line.starts_with('#'))
        .partition(|name| name.starts_with('.'));
    // Code that LLVM thinks rarely runs is in a section with a prefix. Assembly has 1 section for
    // each file, `.text`.
    let functions: String = functions
        .iter()
        .map(|name| format!("*(.text.{name} .text.unlikely.{name})\n"))
        .collect();
    // Only opening a connection reads the 180 KiB of ring's constants.
    let script = format!(
        "SECTIONS {{ .text.hot : {{\n*(.text)\n{functions}}} }} INSERT BEFORE .text;\n\
         SECTIONS {{ .rodata.cold : {{ *libring*:*(.rodata .rodata.*) *({}) }} }} INSERT AFTER .rodata;\n",
        tables.join(" ")
    );
    let path = Path::new(&env::var_os("OUT_DIR").expect("cargo sets it")).join("order.ld");
    fs::write(&path, script).expect("the linker script is writable");
    println!("cargo::rustc-link-arg-bins=-Wl,-T,{}", path.display());
}
