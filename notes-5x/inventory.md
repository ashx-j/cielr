# Inventory of an open cielR thread (25 Dec 2026, thread-memory-inventory)

The stack is built and measured: **2.77x for 1 thread alone and 1.87x for each of 5** against the release. My quick version of the best uncovered ideas takes another 74 to 81 KiB off each of 5 threads (**2.00x**). My second idea, ring's P-256 table, gave no measured gain.

What holds the second number back is memory that is not shared. Each of 5 threads has about 532 KiB of its own, and only about 200 KiB of that is data something asked for.

## Branches
There is no pull request.

- **`climb/inventory`, head `69d8506a`.** The stack: s0-heap `7b427f4e`, #77, #70, #87, #92 `80b1a5ae` and #73, with the function list recorded on exactly this code. None was left out. In `src/model/responses.rs` I kept #73's returning buffer over s0's "wait until written", so check that merge if you reuse it.
- **`climb/inventory-small`, head `347d452c`.** Proof 1, on top of the stack.
- `climb/inventory-lab` is deleted. Its scripts are in `/home/server/.cache/claude-tmp/claude-1000/-home-server--t3-worktrees-cielr-t3-c7c7ceb6-f5f3f0270fbff1bf/8585291f-b9bf-4c7f-8d4a-23329c70092b/scratchpad/lab-tools`.

## Lab medians
GitHub runner, 10 rounds, PSS / own memory in MiB:

| | stack | proof 1 |
|---|---|---|
| empty | 1.564 / 0.336 | 1.516 / 0.281 |
| after a turn with tools | 3.713 / 0.607 | 3.785 / 0.537 |
| long, loaded | 3.557 / 0.635 | 3.486 / 0.553 |
| each of 5 | 1.125 / 0.516 | 1.053 / 0.442 |
| turn CPU, ms | 27.78 | 27.85 |
| long build CPU, ms | 237.7 | 239.3 |
| alone / each of 5 | 2.77x / 1.87x | 2.79x / 2.00x |

- **A second run repeated it:** each of 5 went from 1.127 to 1.046.
- **After a tool turn, proof 1's PSS is higher in both runs,** although its own memory fell. The likely cause is that I did not record the function list again for it.
- **Sessions started as Ciel starts them hold much more.** With `--real`, the stack has 3.35 empty, 6.09 after a turn, 6.03 long and 1.74 for each of 5. The function list does not cover that code, and #109 works on it.

## Own memory by mapping, KiB

| | empty | text turn | tools turn | long | 1 of 5 |
|---|---|---|---|---|---|
| heap | 248 | 348 | 448 | 468 | 380 |
| main stack | 28 | 72 | 68 | 64 | 68 |
| pool threads' stacks | 32 | 52 | 56 | 40 | 28 to 44 |
| stdout thread's stack | 4 | 4 | 4 | 4 | 4 |
| `.data`, `.bss`, relocated tail | 20 | 20 | 20 | 20 | 20 |
| zig's `malloc` and main thread's TLS | 12 | 16 | 16 | 12 | 12 to 16 |
| **sum** | **344** | **512** | **612** | **608** | **512 to 532** |

Page tables add 56 to 72 KiB per process, but PSS does not count them.

### What the heap holds, KiB
These come from a build that logs every allocation, so the totals differ a little from the table above.

| | empty | text | tools | long | 1 of 5 |
|---|---|---|---|---|---|
| live, as asked for | 144 | 191 | 290 | 311 | 195 |
| rounding to block sizes | 19 | 26 | 34 | 31 | 26 |
| free blocks in used pages | 49 | 59 | 56 | 58 | 60 |
| free pages kept | 28 | 60 | 128 | 76 | 88 |
| chunk heads | 8 | 12 | 12 | 12 | 12 |
| **resident** | **248** | **348** | **520** | **488** | **380** |

The new head of s0-heap keeps about 18 KiB more per thread of 5 than the old head (359 against 341).

### Largest live objects in 1 of 5 threads, KiB

| | size |
|---|---|
| root certificates, about 117 | 68 |
| HTTP connection with its TLS session and buffers | 45 |
| tokio's signal table, 64 channels | 26 |
| TLS session cache, room for 32 servers | 16 |
| system prompt and tools JSON | 12 |
| std's stdin and stdout buffers, unused | 9 |
| cielR's own stdin buffer | 8 |
| tokio's timers | 6 |
| log entries | 4 |

- **Second connection.** In about 1 of 5 pinned runs, a race in hyper opens one. It costs about 40 KiB and another handshake. #81 fixes it.
- **Long thread.** Its log entries take 93 KiB, about half unused, because the vector doubles on the first push after a resume.
- **Main stack.** The TLS handshake sets its depth, below large reqwest and proxy frames.

## Program pages, KiB in memory -> KiB in pages really used

| | size | empty | text | tools | long | each of 5 |
|---|---|---|---|---|---|---|
| listed code | 4451 | 832 -> 520 | 2176 -> 1612 | 2560 -> 2004 | 2304 -> 1816 | 2368 -> 1876 |
| other code | 2743 | 64 -> 4 | 64 -> 4 | 64 -> 4 | 128 -> 20 | 64 -> 0 |
| listed constants | 138 | 138 -> 79 | 138 -> 107 | 138 -> 115 | 138 -> 103 | 138 -> 111 |
| other constants | 716 | 116 -> 36 | 244 -> 220 | 244 -> 220 | 244 -> 220 | 244 -> 220 |
| relocated data | 254 | 104 -> 32 | 104 -> 44 | 104 -> 52 | 104 -> 48 | 104 -> 48 |
| unwinding tables | 550 | 0 | 0 | 0 | 0 | 0 |
| **total** | | **1260 -> 676** | **2732 -> 1992** | **3116 -> 2400** | **2924 -> 2212** | **2924 -> 2260** |

- **Used pages are mostly unused inside.** Counted in 64-byte lines, on an earlier stack, a tools session touches 1,186 KiB, a text turn 950 and an empty thread 341.
- **What 5 threads share.** They share all program pages, which costs each 570 to 683 KiB of PSS. They share none of their own memory.

## Best case
These are my estimates, not measurements.

| | now | only used pages mapped, own memory near what is needed |
|---|---|---|
| own memory, each of 5 | 532 KiB | 180 to 250 KiB |
| each of 5 | 1.125 MiB | about 0.69 MiB, 3.1x |
| 1 thread alone, mean | 2.95 MiB | about 1.9 MiB, 4.2x |

With only the used 64-byte lines in memory, the floor is about 0.41 MiB for each of 5 (5x) and 1.1 MiB alone (7.5x). No real layout reaches that.

## Recommended changes, largest first
Gains are per thread of 5.

1. **Finish #81 with `climb/small-private-2`.** I estimate about 90 KiB: a smaller connection, a shallower stack, a smaller session cache and C's `malloc` on cielR's heap. It saves 40 more whenever hyper would open its second connection. CPU should fall, because about 150 KiB less code runs. The risk is owning an HTTP client. Open attempts cover it, but nobody has measured it on this stack.
2. **Take proof 1's 3 uncovered parts.** Measured together with the `malloc` commit from item 1, they save 74 to 84 KiB of own memory. CPU stayed inside the spread.
   - The signal table with 17 channels instead of 64 saves about 30. My version overrides a libc function, which is a hack: any code that needs a signal above 17 would fail. A small tokio change is cleaner.
   - Reading stdin into a stack buffer and skipping std's buffers saves about 16. The risk is low.
   - 14 block sizes instead of 26 save 16 to 24. The risk is more rounding in unusual loads.
3. **Keep fewer free pages in the heap.** An idle thread keeps 64 to 88 KiB, and the new head added about 18 of it. Lowering that costs page faults, so whoever owns s0-heap should weigh it. It must happen when memory is freed, because trimming at idle is not allowed.
4. **Use fewer pool threads.** This saves 16 to 40 KiB, but only in the 10 seconds after work, when the threads end anyway. `climb/pool-trips` covers part of it.
5. **Shrink the log entries of long threads.** Smaller entries and no doubling after a resume save an estimated 45 to 60 KiB, only in the long state. Reading the prompt and tools JSON from the log saves 12 more in every state. Neither is covered beyond a mention in #87.
6. **Try the P-256 table only together with a new recording.** It is 148 KiB in memory, and 4.6 KiB of it is read. That makes the ceiling 148 KiB alone and 30 for each of 5.
   - Against a control build with the same crate paths, each of 5 was 1.194 against 1.192 MiB, and after a turn 4.180 against 4.184.
   - 64 KiB of the table did leave memory, but the program pages in total did not shrink. The other 84 KiB stay because their 64 KiB windows are still loaded for the constants beside them.
   - It also needs a patched ring in the certificate check, so I rank it last.

I would leave the root certificates alone. Packing them saves only 10 to 20 KiB, and reading them from the file on demand breaks connections if that file changes.

## Check against `lab.py`
- **Agrees.** Sections, own memory and the kernel's 8 KiB page add up to Rss exactly. My snapshots match the medians within 2% for empty, tools and each of 5.
- **Long is about 3% lower** in my single snapshot, 3.45 against 3.56 MiB.
- **The heap replay reads low,** 340 to 368 KiB where the heap holds 368 to 380. It models the old rule for giving pages back, so the replay-based savings in items 1 and 2 are approximate.
- **Unexplained.** Own memory is about 45 KiB higher on the runner than on thinkpad2. The new heap head explains 18 of it.

## Not checked
I did not run the test suite, the differ, the limits, the Claude route's tests or Windows on either branch. In the first recording some Claude and tools tests failed in the sandbox, which has no Claude Code, and I did not look into them. There are no instruction counts, because that run timed out in the queue.

## Next
I would split item 2 into its own attempt with a fresh function list, and measure #81 on this stack. By my estimate, both together bring each of 5 to about 0.96 MiB (2.2x).
