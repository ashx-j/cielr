//! Puts the functions cielR runs, and the constants it reads, next to each other in the Linux
//! binary, which it ships for. Linux maps the binary in pieces of 64 KiB, so a thread also holds what
//! lies around the code it runs. In this order an empty thread holds about 1.4 MiB of the binary, and
//! one after a turn about 3.6. See `scripts/layout/layout.py`.
//! It also packs the root certificates that `src/roots.rs` keeps in the binary.

use std::path::Path;
use std::{env, fs, io};

use webpki_roots::TLS_SERVER_ROOTS;

const ORDER: &str = "scripts/layout/order.txt";
/// The constants after this title are read by some turns only, those before it by every one.
const SOME_TURNS: &str = "# Constants the sessions read.";
const ONE_MALLOC: &str = "scripts/one-malloc.ld";

fn main() {
    println!("cargo::rerun-if-changed={ORDER}");
    println!("cargo::rerun-if-changed={ONE_MALLOC}");
    let out = env::var_os("OUT_DIR").expect("cargo sets it");
    let out = Path::new(&out);
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        write_known_roots(out).expect("the folder is writable");
    }
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("musl") {
        return;
    }
    let (mut functions, mut constants, mut pointers) =
        (String::new(), String::new(), String::new());
    let mut of_every_turn = String::new();
    let Ok(order) = fs::read_to_string(ORDER) else {
        return println!("cargo::error={ORDER} is missing, `git restore {ORDER}` gets it back");
    };
    for name in order.lines() {
        if name == SOME_TURNS {
            of_every_turn = std::mem::take(&mut constants);
        } else if name.starts_with(".rodata.") {
            constants += &format!("*({name})\n");
        } else if name.starts_with(".data.rel.ro.") {
            pointers += &format!("*({name})\n");
        } else if !name.starts_with('#') {
            // Code that LLVM thinks rarely runs is in a section with a prefix, and zig's own C library
            // in one with another prefix once the binary is stripped.
            functions += &format!("*(.text.{name} .text.unlikely.{name} .text..L{name})\n");
        }
    }
    // The assembly has 1 section for each file, `.text`, which has no name to list. Each connection
    // runs ring's, so all of it is in front of the listed functions.
    // The C library's constants are the ones that are neither ring's nor in an object of `cielr`. Each
    // connection reads ring's tables, of which one has 148 KiB, and a thread without one stays before them.
    // cielR's own unnamed constants get new names with every change, so the list leaves them out. They
    // come first among the `.Lanon`, and fit in 1 piece of 64 KiB when they start with it. The rest is cold.
    // A thread writes to few of its statics. The large ones it leaves alone, or rarely needs, are at the
    // ends of `.data` and `.bss`. The constants before them end with a page, because Linux would take a
    // private one to clear the rest of it.
    let order = format!(
        "SECTIONS {{ .text.hot : {{\n*(.text)\n{functions}}} }} INSERT BEFORE .text;
SECTIONS {{
.rodata : {{ *(.rodata.cst* .rodata.str*)\n*(EXCLUDE_FILE(*libring*) .rodata EXCLUDE_FILE(*libring* */cielr[.-]*.o) .rodata.*)\n{of_every_turn}*libring*:*(.rodata .rodata.*)\n{constants}}}
.rodata.cold ALIGN(65536) : {{ *(.rodata..Lanon.*) *(.rodata._R* .rodata.unlikely.* .rodata..L*) }}
}} INSERT BEFORE .gcc_except_table;
SECTIONS {{ .data.rel.ro : {{
{pointers}*(.data.rel.ro..Lanon.*)
*(.data.rel.ro .data.rel.ro.*)
. = ALIGN(4096);
}} }} INSERT AFTER .got;
SECTIONS {{ .data.large : {{ *(.data.*MAPPINGS_CACHE) . = ALIGN(4096); }} }} INSERT BEFORE .data;
SECTIONS {{ .bss.large : {{ *(.bss.__pthread_tsd_main) *(.bss._ZN*) }} }} INSERT AFTER .bss;\n"
    );
    // zig reads only the last script it gets, so both are in 1 file.
    let one_malloc = fs::read_to_string(ONE_MALLOC).expect("the script is readable");
    let path = out.join("bin.ld");
    fs::write(&path, one_malloc + &order).expect("the linker script is writable");
    println!("cargo::rustc-link-arg-bins=-Wl,-T,{}", path.display());
}

/// Writes the bytes of the roots Mozilla trusts one after the other, for `src/roots.rs`. The crate's
/// own list would have a table of pointers, and its bytes are in unnamed constants, which the linker
/// cannot put next to what a thread reads.
fn write_known_roots(out: &Path) -> io::Result<()> {
    let (mut bytes, mut lengths) = (Vec::new(), Vec::new());
    for root in TLS_SERVER_ROOTS {
        let constraints = root.name_constraints.as_deref().unwrap_or_default();
        let parts: [&[u8]; 3] = [&root.subject, &root.subject_public_key_info, constraints];
        bytes.extend(parts.concat());
        lengths.push(parts.map(<[u8]>::len));
    }
    fs::write(out.join("known_roots.bin"), &bytes)?;
    let source = format!(
        "static KNOWN: [u8; {}] = *include_bytes!(\"known_roots.bin\");
static KNOWN_LENGTHS: [[u16; 3]; {}] = {lengths:?};\n",
        bytes.len(),
        lengths.len(),
    );
    fs::write(out.join("known_roots.rs"), source)
}
