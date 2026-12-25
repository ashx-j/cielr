//! `scripts/one-malloc.ld` works only while zig's allocator has the name it looks for.
#![cfg(target_os = "linux")]

use std::fs;
use std::process::Command;

#[test]
fn a_program_that_reaches_the_malloc_of_zig_does_not_link() {
    let folder = std::env::temp_dir().join(format!("cielr-one-malloc-{}", std::process::id()));
    fs::create_dir_all(&folder).unwrap();
    let source = folder.join("main.c");
    let link = |call: &str, strip: &str| {
        let text =
            format!("#include <stdlib.h>\n#include <string.h>\nint main(void) {{ {call}; }}");
        fs::write(&source, text).unwrap();
        let linked = Command::new("scripts/zig-cc")
            .args([
                "--target=x86_64-unknown-linux-musl",
                "-Wl,--gc-sections",
                strip,
            ])
            .args(["-Wl,-T,scripts/one-malloc.ld", "-o"])
            .args([&folder.join("main"), &source])
            .output()
            .unwrap();
        String::from_utf8(linked.stderr).unwrap()
    };
    // zig names its functions in 2 ways, one for a program without symbols.
    for strip in ["-Wl,--strip-all", "-Wl,--strip-debug"] {
        assert_eq!(link("return 0", strip), "");
        for call in [
            "free(malloc(9))",
            "free(strndup(\"a\", 1))",
            "free(aligned_alloc(64, 9))",
        ] {
            let said = link(call, strip);
            assert!(
                said.contains("discarded section"),
                "{call}, {strip}: {said}"
            );
        }
    }
    fs::remove_dir_all(&folder).unwrap();
}
