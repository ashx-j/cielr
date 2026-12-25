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
    // Code that LLVM thinks rarely runs is in a section with a prefix. Assembly has 1 section for
    // each file, `.text`, and most of what is linked of it runs too.
    let functions: String = fs::read_to_string(ORDER)
        .expect("the order is readable")
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(|name| format!("*(.text.{name} .text.unlikely.{name})\n"))
        .collect();
    let script = Path::new(&env::var_os("OUT_DIR").expect("cargo sets it")).join("order.ld");
    // Nothing may reach zig's `malloc`, since `src/heap/c.rs` has cielR's. The linker fails if
    // anything does.
    fs::write(
        &script,
        format!(
            "SECTIONS {{
/DISCARD/ : {{ *(.bss..Lheap.SmpAllocator.global) }}
.text.hot : {{\n{functions}*(.text)\n}}
}} INSERT BEFORE .text;\n"
        ),
    )
    .expect("the linker script is writable");
    println!("cargo::rustc-link-arg-bins=-Wl,-T,{}", script.display());
}
