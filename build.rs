//! Puts the functions cielR runs, and the constants it reads, next to each other in the Linux
//! binary, which it ships for. Linux maps the binary in pieces of 64 KiB, so a thread then holds a
//! third of the pages. See `scripts/layout/layout.py`.

use std::path::Path;
use std::{env, fs};

const ORDER: &str = "scripts/layout/order.txt";
const ONE_MALLOC: &str = "scripts/one-malloc.ld";

fn main() {
    println!("cargo::rerun-if-changed={ORDER}");
    println!("cargo::rerun-if-changed={ONE_MALLOC}");
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("musl") {
        return;
    }
    let (mut functions, mut constants, mut pointers) =
        (String::new(), String::new(), String::new());
    for name in fs::read_to_string(ORDER)
        .expect("the order is readable")
        .lines()
    {
        if name.starts_with(".rodata.") {
            constants += &format!("*({name})\n");
        } else if name.starts_with(".data.rel.ro.") {
            pointers += &format!("*({name})\n");
        } else if !name.starts_with('#') {
            // Code that LLVM thinks rarely runs is in a section with a prefix.
            functions += &format!("*(.text.{name} .text.unlikely.{name})\n");
        }
    }
    // What the list leaves out is cold, apart from cielR's own unnamed constants. Those get new
    // names with every change, and come first among the `.Lanon`. A connection reads ring's. The
    // assembly has 1 section for each file, `.text`.
    let order = format!(
        "SECTIONS {{ .text.hot : {{\n*(.text)\n{functions}}} }} INSERT BEFORE .text;
SECTIONS {{
.rodata : {{ *(.rodata.cst* .rodata.str*)\n{constants}}}
.rodata.cold : {{ *libring*:*(.rodata .rodata.*) *(.rodata..Lanon.*) *(.rodata._R* .rodata.unlikely.* .rodata..L*) }}
}} INSERT BEFORE .gcc_except_table;
SECTIONS {{ .data.rel.ro : {{\n{pointers}*(.data.rel.ro..Lanon.*) }} }} INSERT AFTER .got;\n"
    );
    // zig reads only the last script it gets, so both are in 1 file.
    let one_malloc = fs::read_to_string(ONE_MALLOC).expect("the script is readable");
    let path = Path::new(&env::var_os("OUT_DIR").expect("cargo sets it")).join("bin.ld");
    fs::write(&path, one_malloc + &order).expect("the linker script is writable");
    println!("cargo::rustc-link-arg-bins=-Wl,-T,{}", path.display());
}
