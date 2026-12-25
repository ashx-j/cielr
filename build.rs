//! Puts the functions cielR runs, and the constants it reads, next to each other in the Linux
//! binary, which it ships for. Linux maps the binary in pieces of 64 KiB, so an empty thread then
//! holds about a third of the pages, and one after a turn about half. See `scripts/layout/layout.py`.

use std::path::Path;
use std::{env, fs};

const ORDER: &str = "scripts/layout/order.txt";

fn main() {
    println!("cargo::rerun-if-changed={ORDER}");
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
        } else if let Some(name) = name.strip_suffix(".cold") {
            functions += &format!("*(.text.split.{name})\n");
        } else if !name.starts_with('#') {
            // Code that LLVM thinks often or rarely runs is in a section with a prefix.
            functions += &format!("*(.text.{name} .text.hot.{name} .text.unlikely.{name})\n");
        }
    }
    // The assembly has 1 section for each file, `.text`, which has no name to list. Each connection
    // runs ring's, so all of it is in front of the listed functions.
    // `.text.split` has the parts of functions that never ran when the profile was recorded.
    // Constants that the list leaves out are cold, apart from cielR's own unnamed ones. Those get
    // new names with every change, and come first among the `.Lanon`. A connection reads ring's.
    // A thread writes to less than 1 page of `.data` and `.bss` together. So the large things it
    // leaves alone, or rarely needs, are at their ends. The constants before them end with a page,
    // because Linux would take a private one to clear the rest of it.
    let script = format!(
        "SECTIONS {{ .text.hot : {{\n*(.text)\n{functions}}} }} INSERT BEFORE .text;
SECTIONS {{ .text.split : {{ *(.text.split.*) }} }} INSERT AFTER .text;
SECTIONS {{
.rodata : {{ *(.rodata.cst* .rodata.str*)\n{constants}}}
.rodata.cold : {{ *libring*:*(.rodata .rodata.*) *(.rodata..Lanon.*) *(.rodata._R* .rodata.unlikely.* .rodata..L*) }}
}} INSERT BEFORE .gcc_except_table;
SECTIONS {{ .data.rel.ro : {{
{pointers}*(.data.rel.ro..Lanon.*)
*(.data.rel.ro .data.rel.ro.*)
. = ALIGN(4096);
}} }} INSERT AFTER .got;
SECTIONS {{ .data.large : {{ *(.data.*MAPPINGS_CACHE) . = ALIGN(4096); }} }} INSERT BEFORE .data;
SECTIONS {{ .bss.large : {{ *(.bss.__pthread_tsd_main) *(.bss._ZN*) }} }} INSERT AFTER .bss;\n"
    );
    let path = Path::new(&env::var_os("OUT_DIR").expect("cargo sets it")).join("order.ld");
    fs::write(&path, script).expect("the linker script is writable");
    println!("cargo::rustc-link-arg-bins=-Wl,-T,{}", path.display());
}
