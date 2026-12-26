"""Puts the checking heap (checked.rs) into a checkout of a candidate that has src/heap.rs: apply.py <checkout> [selftest folder]

It leaves the heap's own code as it is, but for 1 call in `realloc` before a block that moved is freed. The self test gets the
same files. It changes the checkout and is for the lab alone, so never commit what it leaves.
"""
import shutil, sys
from pathlib import Path

HERE, SRC = Path(__file__).parent, Path(sys.argv[1]) / "src"
def swap(path, old, new):
    text = path.read_text()
    if text.count(old) != 1: sys.exit(f"apply.py: {path} has {text.count(old)} times, and not once:\n{old}\nAdapt climb/heap to the candidate.")
    path.write_text(text.replace(old, new))

if not (SRC / "heap.rs").exists(): sys.exit("apply.py: this commit has no src/heap.rs, so there is nothing to check")
swap(SRC / "heap.rs", "                self.give(block, size, align);\n", "                crate::checked::moved(block, size, align);\n                self.give(block, size, align);\n")
swap(SRC / "heap.rs", "\nmod system;\n", """
mod system;

/// The memory a block of this size really has.
pub fn room(size: usize, align: usize) -> usize {
    match class_of(size, align) {
        Some(class) => CLASSES[class].0,
        None => size.next_multiple_of(PAGE),
    }
}
pub const LARGEST_BLOCK: usize = LARGEST_CLASS;
""")
assert "const LARGEST_RUN: usize = 64;" in (SRC / "heap.rs").read_text(), "checked.rs has another LARGEST_RUN"
# What a turn calls, where the candidate's heap has it. The self test calls these 3, which do nothing in a heap without them.
heap = (SRC / "heap.rs").read_text()
def forward(name): return f"""    pub fn {name}(&self) {{
        let _inside = Inside::new();
        kept("{name}", || self.heap.{name}())
    }}
"""
HOLDS = "\nimpl Checked {\n"
for name in ("hold", "release", "pause"):
    HOLDS += forward(name) if f"pub fn {name}(&self)" in heap else f"    pub fn {name}(&self) {{}}\n"
if "pub fn holds(&self)" in heap: HOLDS += "    #[cfg(test)]\n    pub fn holds(&self) -> isize { self.heap.holds() }\n"
HOLDS += "}\n"
(SRC / "checked.rs").write_text((HERE / "checked.rs").read_text() + HOLDS)
swap(SRC / "main.rs", "static HEAP: heap::Heap = heap::Heap::new();", "static HEAP: checked::Checked = checked::Checked::new();")
swap(SRC / "main.rs", "\nmod heap;\n", "\nmod heap;\n#[allow(warnings)]\nmod checked;\n")
if len(sys.argv) > 2:
    to = Path(sys.argv[2]) / "src"
    for file in ("heap.rs", "checked.rs", "limits.rs"): shutil.copy(SRC / file, to)
    shutil.copytree(SRC / "heap", to / "heap", dirs_exist_ok=True)
