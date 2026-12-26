# Log of the climb

What was tried to make cielR cost less than release 0.1.0 (commit 61688f2), and what came of it. The newest entry is on top. "Judge" is `scripts/judge.sh`, "exam" is the benchmark in `cielr-bench`, and "lab" is the climb's own quick measurement (branch `climb/lab`), which decides nothing.

## What we know about the floor

- **CPU.** The exam's scripted work sends 346 MB and streams about 6,000 pieces at a real model's pace. A bare client needs at least 219 ms for the bodies and 246 to 456 ms for the pieces on the exam's machine. So 294 ms, 10x less than the release's 2,935, cannot be reached. Most of a paced piece's cost is the processor waking up at a low clock.
- **Sending**, in ms of CPU per MB: rustls with 256 KiB writes 0.63, reqwest with a new 64 KiB buffer per piece (the release) 2.07, with 16 KiB pieces 1.03, with reused 256 KiB buffers 0.86. A buffer of 32 KiB or more is a fresh mapping each time.
- **Memory.** An open thread of the release holds 868 KiB of its own after 3 small turns: 455 are free memory the allocator keeps, 284 live data, 88 the main thread's stack, 48 the stacks of pool threads.

- **What a user notices.** With a provider 20 or 60 ms away, everything local before a request is about 1.5 ms of a turn's 31 to 92 ms. All of level 3 (ab1cbac) sends the first request of a second turn at most 0.4 ms earlier than 0.1.0. What saves real time is work that overlaps with the network: connecting while a slow MCP server (30 ms per answer) still starts brings the first turn and a resume 32 to 100 ms forward. The lab's provider is on the same machine and hides both, and it hid a 10 ms wait that cost 11 ms. Test each change of the start with a distant provider too (`climb/review-start`, `far.py`).

- **A real stream comes in bursts.** Recorded on 25 December with 10 requests to the ChatGPT route (gpt-6.3-astra and gpt-6.2-astra writing a file of 150 lines): a burst about every 320 ms, with 1 to 10 reads that lie 0.02 to 0.2 ms apart, and 4.6 to 5.9 events per read. One such answer wakes cielR about 90 times for 1,220 events. The exam and the lab send the pieces evenly, so they show more CPU per answer than a user has, and an idea that merges wakeups looks better there than it is.

## Attempts

### 3. MERGED: the constants an open thread reads lie next to each other, and guards for the log, #144 (3f7ac828, rebased as ff20c7c9, main 83733b3e)

It holds the 5 commits of #145: a line that something else added or half cut off no longer loses the thread, and a write never lands behind a gap.

**Exam of 3f7ac828:** all limits kept, correctness same, 5 rounds. Memory **2.11x** (2.10 to 2.13, each of 5 open threads 0.994 MiB; 1 thread alone 2.79x), speed **1.44x** (1.43 to 1.50, CPU over all work 2,923 to 2,004 ms; a replayed turn 1.78x; start 2.35x; resume 1.88x). The CPU is the same as in step 2 (1,985 ms): the release was cheaper in this run. sha256 665b5ef2, seed b6d0bbca, ledger lines 92 and 93. The reading found nothing to reject. Its 2 notes: the log is cut before the new lines are written, so a crash between the two loses only bytes that no reader took, and a failed sync keeps refusing writes after a resume.

Judge (runner): REVIEW, memory 18.3 to 17.5 (-4.6%), CPU 90.9 to 90.1 ms (level), new session 1.65 to 1.42 MiB, long thread loaded 3.49 to 3.20, all times level. `limits`: 0 of 96 worse. `differ`: only `resume` seed 10, as in step 2. Late tool updates: 0 of 7,200.

### 2. MERGED: the history in the log, an HTTP client of cielR's own, and shared root certificates, #134 (545c2f96, main 66a5aa18)

It holds levels 2 (#116), 3a (#130) and 3b (#105) of the stack, the guarantee that the client hears of a tool call's end before the provider does (#143), and the root certificates that 5 threads share. The entries below about these levels say why each of them did not merge alone.

**Exam of 545c2f96:** all limits kept, correctness same, 5 rounds, 37 of 195 measurements disturbed. Memory **2.07x** (2.05 to 2.09, each of 5 open threads 2.105 to 1.019 MiB; 1 thread alone 8.17 to 3.06, 2.67x), speed **1.51x** (1.42 to 1.57, CPU over all work 3,084 to 1,985 ms; a replayed turn 48.3 to 31.8 ms, 1.86x; start 2.45x; resume 2.06x). sha256 f9e7dd3e, seed a6fb55ed, ledger lines 90 and 91. The reading found nothing to reject. It names what the benchmark does not see: the log on a disk with a cold cache, reads from the page cache on ext4, and clients on sockets.

Judge (runner): REVIEW, memory 21.5 to 18.5 (-14.3%), CPU 109.8 to 97.1 ms (-13.5%). `limits`: 0 of 96 worse. `differ`: 1,965 sessions, only `resume` seed 10 differs, on purpose: a log cut in the middle of a line no longer loses the thread. Late tool updates: 0 of 76,800 calls, 241 in 0.1.0. On Windows each of 5 threads holds 1.8% more private memory than 0.1.0 (3f103b3c), a coding turn costs 9.6% less CPU, and a provider's refusal during an upload is kept in 100 of 100 turns and not in 8.

Worse, and accepted: 1 empty thread alone holds 1.65 MiB in the judge, main 1.50 (climb/s5 repairs it). A long thread's request waits for its log when the page cache lost it: 585 ms in a play on a disk of 20 MB/s, 1.3 ms warm. A client that never catches up can cost 100 ms per request.

**Read before a release:** nobody with a background in cryptography has read `src/session/sum.rs` and `src/approvals/file_hash.rs`.

### 1. MERGED: the order of the binary, a heap of cielR's own, and requests that leave in fewer writes, #123 (ebbf6b7c, main 623e99b6)

What it does:

- **Order of the code (#87, #109, #111).** Linux maps a file in pieces of 64 KiB, so a thread that runs 2 MB of scattered functions keeps most of the 7 MB binary in memory. `scripts/layout/` records real use (both subscriptions, both key routes, tools, MCP servers, a Claude Code thread) and writes `order.txt`, and the linker puts the listed functions and constants next to each other. The check in CI fails when more than 3% of the functions that run are missing from the list.
- **A heap of its own on Linux (#92, #108).** `src/heap.rs` replaces zig's `SmpAllocator`, which keeps 1 set of free lists per CPU and never gives memory back (see "main's memory grows in long threads"). It returns free pages after a turn, in the turn's own time.
- **Requests (3 commits on `src/model/responses.rs`).** Each piece of a body leaves in 1 write with its frame, and an answer that arrives before the request ends is kept. The release loses many of these answers: it reports a broken connection instead of the provider's reason.

Judge (runner): REVIEW, memory 37.2 to 22.4 (-39.7%), CPU 184.4 to 163.2 ms (-11.7%). `differ.py`: 0 of 1,965 sessions differ. Lab, medians of 3 runners: a thread as Ciel opens it 6.21 to 1.79 MiB empty and 8.94 to 5.21 after a turn, CPU of a turn -8.9%, of building a long thread -30%, of a resume -34%.

Worse than the release, and accepted: 8 greps at once cost 7 to 12% more CPU on Intel and 8 finds 4 to 15% more, with the same time. 8 mixed searches take up to 6% more of both. In 1 case of the older refusal test, 9 of 720 early answers got lost with 1 image, 1 of 720 before. All other cases got better, for example 0 of 1,620 against 95 with 1 or 2 images and 1 MB of text.

Exam of d17b39ec: all limits kept, correctness same, 11 rounds. Memory **1.76x** (each of 5 open threads 2.10 to 1.20 MiB; 1 thread alone 8.16 to 4.32, 1.89x), speed **1.15x** (start to first request 6.26 to 5.91 ms with a floor of 3.58; CPU over all work 3,023 to 2,612 ms, 1.16x; a replayed turn 47.4 to 41.7 ms, 1.17x; resume to first request 27.1 to 24.3 ms, 1.16x). It was not merged, because the examiner found 2 faults by reading: a large text left in 1 piece on the Anthropic route, and an early answer hid the error of an image that could not be read. Our own auditor had found the first one an hour before. Read the diff as the examiner does BEFORE the exam.

Exam of 05237c08, the repaired version: all limits kept, correctness same, 11 rounds, 118 of 429 measurements disturbed. Memory 1.67x (each of 5), speed 1.10x (start to first request). Its list of functions was older than its code, which costs memory. It was not merged, because the examiner found 2 more faults by reading: after a failed request the look for an unreadable image had no deadline, and a connection that broke inside the body counted as a paid request, so a key route sent it again 1 time instead of 3. 2 other readers had missed both.

**Exam of ebbf6b7c, merged.** All limits kept, correctness same, 8 rounds, 7 of 312 measurements disturbed, and the reading found nothing that calls for a rejection. Memory **1.75x** (1.73 to 1.77, each of 5 threads 2.10 to 1.20 MiB; 1 thread alone 1.93x), speed **1.14x** (1.10 to 1.16, start to first request 6.24 to 5.91 ms with a floor of 3.58; CPU 1.15x, a replayed turn 1.24x, resume to first request 1.16x). Judge: REVIEW, memory 37.2 to 21.9 (-41.4%), CPU 192.8 to 169.3 ms (-12.2%). Since 05237c08: thread stacks that cannot get a huge page (38% of idle processes did where Linux uses them on its own), both repairs, and a new list. The examiner noted about 49 more page faults for 5 threads in the first turn after idle.

What we learned:

- For each of 5 open threads 1 KiB of own memory weighs as much as 5 KiB of the binary, because the threads share the binary.
- An exam from a noisy laptop is worth nothing. The first try (an older version of this) was inconclusive: 1.77x for 1 thread, 1.57x for each of 5, CPU 1.11x. Since then nothing else runs on that machine during an exam.
- A list of functions gets stale with every larger change. With the old list an empty thread of the next step took 2.56 MiB, with a new one 1.58. So the recording is always the last commit.
- Measure with transparent huge pages set to `always` too. A 2 MiB stack got a whole huge page for its first byte.
- Every fault an examiner found was a small change on a path that rarely runs: a wait without a deadline, a retry limit that got lower in 1 case, an error that hid another. Readers who know that find more.
- `Vec` and zeroed memory: the heap has to keep `errno`, return zeroed memory for `calloc` and survive a thread that ends. `climb/lab` has a checking heap that proves it (`climb/ci/run.sh checked`).

### Ideas that did not work

- **A runtime of cielR's own instead of tokio** (study, branch `climb/runtime-study`). Saves 0.1 to 0.2 MiB per process and under 1 us per streamed event, for about 1,000 lines of wakeup code. The prototype lost a wakeup that every simple test had missed. What helped is tokio's own `LocalRuntime` in place of `LocalSet`: it ends the waits of 0 ms (2,177 in a coding turn, then 6), and is part of #70.

## Fact: main's memory grows in long threads

A thread of 200 turns on 4 CPUs held up to 266 MiB of its own memory on the `anthropic` route and up to 39 MiB on `chatgpt`, with a live heap of about 6 MiB. The cause is zig's `SmpAllocator`: 1 set of free lists per CPU, and a thread that moves to another set does not see the blocks it freed before. A run pinned to 1 CPU does not show it, so measure memory without pinning. cielR's own heap (#82) ends it: 6.6 MiB at most, 1.4 MiB at most together with the history in the log (#73).

## Parked: the turn loop, #72 (df57b4c)

Idea: append to the thread's log on the runtime thread instead of through the blocking pool, and clone and buffer less between requests. A round with a read-only tool took 50 us less CPU (5 to 6%), nothing measurable on a whole turn. The review found that a slow append then freezes every thread of the process: with writes delayed by 1.5 s the other thread's text stopped 5 times for 1.5 s (0.04 s on main), and on a busy laptop's ext4 a single append took 517 ms. So file writes stay off the runtime thread. No lost work and no change to the order of writes and syncs was found.

## Parked: optimize cielR's own code for size, #78 and climb/less-code-2 (14bf254)

Saves 270 KB of the functions a session runs, but turns automatic vector code off, so loops over bytes get 2 to 5 times slower and need `memchr` or the like. With 3 of them replaced a tool turn still takes 4.6% more instructions than the same code at the normal setting. Kept: the commit that puts `memchr` into the 3 searches (e98cdd7), 4.0% fewer instructions in a tool turn at the normal setting. Sizing down dependencies gains 49 KB more for 5% CPU. A profile that moves unused blocks away gets more, see there.

## Rejected: read the root certificates on demand, #75 (45448a1)

Took 0.24 MiB off an empty thread on main, but nearly all of that was freed parse memory that cielR's own heap gives back anyway. On top of the heap, keeping no roots at all saves 33 to 48 KiB for each of 5 open threads. The review also showed that roots read after the start change what a running process trusts, that a hanging file freezes it and that a deleted one breaks it. Left to try: decode the roots faster at start, which costs about 0.6 of the 2.4 ms until cielR is ready.

## Rejected: pad jumps away from 32-byte borders, climb/jcc

Kaby Lake decodes a jump that crosses such a border slowly, so padding (`-x86-branches-within-32B-boundaries`) looked like the cure for the slower turn of the first layout. In 180 rounds on thinkpad2 it changed a turn's CPU by -0.9% (-2.2 to +1.5) and its time by +1.4% (+0.4 to +3.2) against the same order without padding, and it grows the file by 2.4%. What helped was the order itself: functions in the order of their first call take a turn's instruction TLB misses from 30,000 to 9,000 in a simulation, and its CPU 2.4% (1.0 to 4.2) below the release. The first layout, alphabetical inside its groups, was 2.5% above it. 32-byte alignment of all functions gained nothing either.

## Rejected in part: start reads while the answer still streams, #93 (2803be5)

`read`, `grep`, `find` and `ls` began as soon as their call was complete in the stream. An 11-request turn waits 2 to 5 of its 15 ms less, also when the pause before the end of the answer is only 1 ms. The review showed that the model can then get an old file next to newer news: a background command or the user changes the file while the answer goes on, and the window is the rest of the answer instead of the moment of the read. Results of a cut-off answer also piled up to 373 MiB, and 2 hanging reads left the log without a pool thread. Some milliseconds are not worth a wrong file for the model. Kept: the sign-in file is read in the pool trip that logs the last tool result, and private paths are looked up on the pool.

## Rejected: reuse the buffers of a request body, #86 (501fc0f)

On main, handing out the same 64 KiB buffers again took 23 to 25% off the CPU of building a long thread, because every new buffer costs page faults. cielR's own heap keeps those pages, so on top of it only 1.9% (4.0% not pinned to 1 CPU) is left, for 60 lines. A first version with only 2 buffers also lost early answers of the provider: hyper then notices that the body was cut before it reads the answer. Left to try: `BODY_PIECE = 64 * 1024 - 16`, so that a piece fits into 1 write with its chunk frame (135 of 332 writes were tiny ones).

## Rejected: sleep through tool arguments (climb/quiet-args, #106, then #140)

While a call's arguments stream, cielR does nothing with the pieces, and the end of the item repeats them. Raising `SO_RCVLOWAT` on the provider's socket for that time took a paced `write` call of 896 pieces from 76.3 to 15.9 ms of CPU and from 931 to 140 wakeups. An event shorter than the mark that nothing follows gets stuck, so it needs a timer of 20 ms (28.3 ms of CPU, 299 wakeups).

It was allowed under conditions, and the last one decided: a recording of a real stream. The limit was 3 events per read, and the recording has 4.6 to 5.9 (see "A real stream comes in bursts"). The nap would save about 40 of 90 wakeups per long call, 1 to 2 ms of CPU, for up to 20 ms of delay. The gain in the lab came from an even pace that the provider does not have.

## Rejected: split and sort the code by a profile, climb/hot-code (2f3534b)

LLVM took a profile of the recorded sessions, moved code that never ran into a part of its own and used the counts for its branches. 4 kinds were built. The best one (branch directions only) took 4.1% off the CPU of all lab plays and 8.3% off a streamed answer. But in a clean pair with lists from the same sessions, a thread held 7.7% more memory when empty, 5.6% more after a turn and 2.2% more for each of 5. The kind that only splits saved 4% for each of 5 with MCP servers, and an empty thread held 17% more.

The reason: a branch that the sessions did not take runs from the split part, and each such place maps up to 64 KiB of the file. The profile also adds 3.8 MB to the repo and 48 minutes to every recording. A gain measured on the sessions that made the profile, or the list, proves nothing: play others. The table of what runs is on `climb/hot-code-table`.

## Seen on the way

musl's static start never applies RELRO, so `.data.rel.ro` and `.got` stay writable in the shipped Linux binary, in the release as well. Making them read-only after the start would be a hardening change of its own.

- **Several client lines in 1 write (parked, not built).** Honest under conditions, but `long` has 1.26 lines per network read and 71% of the reads bring exactly 1. The most it could save is 1.9% of a turn's CPU, and the first line of a read would wait 41 us in the median, 415 us at p90.
- **Fewer trips to the blocking pool (parked).** `long` makes 1,923 trips for 92 requests. 1,415 read the log or an image and go away with `cachestat`. Joining what is left saves about 0.5% of `long`.
- **The symlink check of a path in 1 system call (#98, parked).** `readlink` calls of a turn fall from 642 to 64 and its CPU by 1.6%. While a folder and a link are swapped without pause, a read after the new check hit a protected file in 40% of tries, on main in 17%. Too little gain for a weaker safety check. Its generators found that the heap overwrote `errno`.
- **Sessions as tasks of tokio's `LocalRuntime` (#94, parked).** 1 system call and 2 us less per streamed piece in its own measurement. On 3 runners neither turn, start nor stream got clearly faster, a turn had 26% more context switches, and an empty thread held 0.24 MiB more.
- **Line hashes with AVX2 (`climb/edit-cost-lanes`, parked).** Hashes 8 lines at once and saves 1 ms for the first edit of a 300 KB file on thinkpad2, 0.2 ms on a runner with SHA instructions. That is not worth 290 lines of hand-written SHA-256.
- **Regex, TLS and `ignore` crates compiled for size (parked).** With `opt-level = "s"` a coding turn runs 138 KiB less code of 2,357, a Claude turn 90 KiB less. The start costs 2.6% more instructions in user code and a grep with a pattern 21% more. `"z"` saves less and costs more. cielR's own code is 1,404 of the 2,357 KiB, so the gain is there.
- **tokio's sharded queue for blocking work (parked).** CPU of `long` -0.4% on an NVMe disk (90%: -0.7 to +0.7), -2.9% in /dev/shm, a turn -0.3%. It helps only where file reads go to the pool, which a real disk no longer needs, it is unstable in tokio and drops the order of waiting jobs.
- **Reading the events of the stream in fewer steps (#71, #121, parked).** On thinkpad2 it took 2.7% off the CPU of all plays, on 3 runners and the newer base only 1.2% (streaming alone 4 to 5%). A resumed long thread then held 0.06 MiB more, because fewer allocations also mean fewer looks of the heap for pages it can return. A gain measured on 1 machine and an old base is not a gain yet.
- **14 block sizes instead of 26, each slab 1 page (part of #112, parked).** Together with 2 smaller changes, each of 5 threads held 0.030 MiB less as Ciel starts them (2.5%) and 0.011 MiB less in the exam's setup. Blocks of 2,049 bytes then take 2.01 bytes for each byte asked, 1.27 before. Too little for that and for checking the heap once more.
- **Images stored as base64 (not built).** Would save about 11 ms of `long` (2.7%) and nothing without images, for 33% more disk and a new file format.
- **How low the CPU can go.** On thinkpad2 all plays of the lab need 1,263 ms on 0.1.0. Encrypting, sending and reading the 176 MB that `long` sends takes 124 ms alone, so 10x (126 ms) is impossible as long as every request carries the whole history. Keeping only the kernel, the cipher and base64 leaves about 408 ms (3.1x), with half of cielR's present code about 492 ms (2.6x).

## Rejected after a count: give back free pages inside slabs of the heap

Counted in running processes on 2bc7653d: pages inside slabs of 2 to 7 pages that hold no live block are 12.4 KiB for each of 5 open threads after 2 turns and 16.9 KiB after 11, 1.5 to 2% of a thread's own memory. The rest of the 60 KiB of free blocks lies in pages that also hold a live block, which only other class sizes could change (see the 14 block sizes, #112). Nothing was built.

## Parked: children and signals without tokio's drivers, #129 (410ecd07)

tokio's `signal` and `process` features cost each thread a table of 24 to 28 KiB. Waiting for children through `pidfd_open` and taking SIGTERM with a handler and an `eventfd` removes it: each of 5 threads holds 0.380 MiB of its own instead of 0.405, about 2% of the memory headline. The CPU of a streamed piece does not change (0.9% fewer instructions). 183 lines, 1,122 sessions without a difference, also with a refused `pidfd_open`, which then costs 1 thread for each running child. It changes 9 lines of `engine/claude_code/process.rs`, which only the Claude route runs, so it needs Ash's word.

## What is left of the CPU after level 3 (profile, ca3828b5)

In the exam's mix the paced turn is 47% of level 3's CPU and the building of a long thread 38%. The largest costs: the ACK the kernel sends for each read 19%, sleeping and waking in epoll 9%, the writes of requests 7%, grep and find 6%, cielR's own request code 6%, tokio 5%, reading the log and images 5%, TLS decryption 5%.

- **Fewer ACKs (`TCP_QUICKACK` off before each read), left out.** 9.2% off a paced turn on 3 runners, but 4.0% on the exam's laptop, about 1.3% of all CPU, and a fast turn seemed 8.6% dearer there. A server that holds small packets until the last one is acknowledged could then send text up to 40 ms late.
- **No JSON parsing for argument pieces, not built into anything.** cielR parses them and throws them away. About 1% of all CPU for 8 lines, but broken JSON in such a piece would no longer fail the stream.

## The code between 2 pieces of an answer, packed together (climb/stream-group, 1804762d)

While a model streams, 1 piece runs 114 functions on 92 pages of 4 KiB. A group of its own in the list brings that to 43 pages, but the 850 cache lines stay, because 9 large functions hold most of it and a piece runs a small part of each. A paced turn then takes 1.1% less CPU (0.5 to 1.5). Goes in with the last recording of level 3.

## Parked: one deadline for each stream, #132 (194572a1)

1 `timerfd` for the silence limits of a stream, less work per event. CPU against level 3b (3bf8675d), 60 pairs on 3 runners: `turn+pace` -1.6% (90% range -2.0 to -1.3), `stream+pace` -3.1%, `turn` -1.7%. Too little for what it changes: after a pause of 330 s of the whole process in the middle of an answer, 0.1.0 ends the turn with "went silent mid-stream", and the `timerfd` finishes it. Commit 532e7ed9 (`from_utf8` before the lossy check) stands alone and is not measured alone.

## Parked: tokio's LocalRuntime, #128 (20ce69a7)

Against level 3b with #133, on 3 runners: `turn+pace` over pipes -2.2% CPU (90% range -2.8 to -1.6), `turn` -0.8%, `long` -0.2%, start no change, 1.00x in the exam's mix. Not worth a change of the runtime. A lighter runtime of our own was not tried after this: the epoll waits themselves stay.

## What a second look found after level 3 (Fable, 25 Dec)

Nothing with a proven 3% that needs neither the live benchmark nor the Claude route. Looked at and dropped: direct writes to a client's pipe (Linux takes the pipe's lock before any flag), fewer pool threads (tokio ends idle ones after 10 s, the exam looks after 0.4 s, so only the exam would gain), giving back the 56 KiB of kept free pages (the next turn pays), ring's P-256 table (2.4%, needs a patched ring), TLS tickets shared between processes (rustls cannot export a session), file times in place of the log's checksum (1.3 to 1.9% CPU, a writer inside 1 clock tick gets through), a faster checksum (<1%), 256 KiB writes (<1%), mapping the log into memory (a cut log kills the process), io_uring (many sandboxes block it). Near miss: `write_logged` in `src/model/responses.rs` moves every item to close the gaps between log lines, handing the slices on unmoved saves 0.8 to 1.3% CPU for about 80 lines. Open lead: the constants of the binary that stay resident, 2 to 4% of each of 5 threads or nothing.

## Not merged alone: level 2, #116 (e684862c, 46e64d75)

Tools, stdio over sockets, stacks of 1.5 MiB, the heap's crowd fix. Exam of e684862c: all limits kept, same work, memory 1.70x (each of 5 threads 1.232 MiB, main's exam 1.202), speed 1.14x (start), CPU 1.23x, turn 1.79x, resume 1.15x. The judge rejected 46e64d75: memory +5.6%, CPU -1.1%. The code holds less, the function list held more: its start group had put what a resumed thread runs before what every short turn runs. Remedy: 1 recorded turn per built-in tool, first what a turn with any tool runs, then 1 group per tool (199ade38). Windows: main's limit of 64 events per poll raised the context switches of a coding turn by 56%, level 2 took it out again.

## Not merged alone: level 3a, #130 (b75a7e1f, holds level 2)

The history of a thread stays in its log and not in memory, the system's certificates are decoded faster, less work per request. Exam: all limits kept, same work, memory 1.75x (1.74 to 1.82, each of 5 threads 2.098 to 1.203 MiB), 1 alone 2.50x, speed 1.28x (1.25 to 1.33, CPU), turn 1.95x, start 1.78x, resume 1.97x, sha256 2e3adfc8, seed 007edd90, ledger lines 86 and 87. Against main the lab still saw each of 5 threads 1.4% higher over pipes and an empty thread 2.6%, so it goes on inside level 3b. The judge gave its first list (9368523a) REVIEW: memory -8.49%, CPU -9.06%.

## Rejected: start the hot code at the edge of a 64 KiB window

1 linker line. 1 empty thread alone 1,712 to 1,756 KiB on level 3b, each of 5 threads 1.070 to 1.083 MiB with #134. The order inside the windows matters, not where the first one starts.

## Failed an exam: level 3b, #105 (7b9930b0)

The client heard how a tool call ended only after the request with its result had left, over pipes: `grep` 27 of 80 calls (0.1.0 1, level 3a 8), all 7 tools 35 of 560 (1, 8). 0.1.0 had no guarantee either, its way to the request was only slower than its stdout thread. Every gain on that way and #133's single wake per line made the main thread win. `differ` compares the order on each side and not between them, so nothing of ours showed it, and level 3a passed its exam by luck. Remedy: a guarantee in the code and a play in the lab that counts late updates over hundreds of calls.

## Parked for Ash: fewer acknowledgements while a model streams, #141 (139ba4f2)

Linux acknowledges every small piece as soon as cielR reads it, 22% of the CPU of a paced turn. With `TCP_QUICKACK` 0 from the start of an output item it acknowledges every second one: `turn+pace` -11.1% CPU (90% range -12.5 to -8.6), about -4% in the exam's mix. A sender without `TCP_NODELAY` waits for the acknowledgement, so a few pieces then come up to 40 ms late (p99 25 to 28 ms, before 0.1). The brief allows no later update. The 3 savings it started from do not pay: writing log items out unmoved, `from_utf8` before the lossy check, and arguments without the general parse.

## Not taken: 1 buffer for all requests of a turn, #137 (2abbab75)

CPU -1.4% (0.9 to 1.8) in the exam's mix, but only with a home on `/dev/shm`, where a pool thread reads the log. On a disk with Linux 6.5 or newer a turn has 63 page faults and not 77, the CPU stays, and a thread keeps up to 256 KiB more while a turn runs. A gain that only the benchmark's surroundings give is none.

## Rejected: cut the program's mapping into small pieces

Linux maps 64 KiB around each page that a program touches. `madvise(MADV_DONTDUMP)` on every second piece splits the mapping and stops that: 20 scattered pages held 304 KiB and not 1,280. It lowers only what a process maps. The pages stay in the page cache, so the machine has no more memory than before, and about 270 mappings cost some 50 KiB of kernel memory per process, which the numbers do not show. The same goes for dropping code that ran once.
