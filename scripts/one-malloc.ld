/* Refuses a program that still reaches zig's malloc next to the one in src/heap/c.rs, by throwing
   away what zig's needs. tests/one_malloc.rs checks that zig still names it like this. */
SECTIONS { /DISCARD/ : { *(.bss.*heap.SmpAllocator.global) } } INSERT BEFORE .text;
