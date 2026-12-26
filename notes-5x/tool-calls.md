# Every system call of a tool call, and what to do about it

The code is `climb/s6` at e9c41eda, so with #154 and #162. The recording is run 51904869867 on a GitHub runner with 4 processors, over sockets as Ciel connects, with the log on ext4 and a warm cache. `tool-calls/<tool>.txt` has each call in order: the thread, its time, what it is for, the code that asks, and a mark.

A lab that connects cielR with pipes shows more than a user of Ciel has: each line to the client then goes through a thread of its own and costs 2 more wakes. The first numbers for #154 have that in them.

## What was built, and what it saved

26 Dec, on `climb/s6` at 28e06b4b, over sockets. The savings in "Ideas" below are the estimates from before. They were too high, because they came from a recording in which waits are longer.

| Idea | Built as | Result |
|---|---|---|
| 1, for 1 call that only reads, without the append of the answer | 1a, branch `climb/one-read` | Dropped |
| 1 with the append of the answer | 1b, never built | Closed with 1a |
| 3, the end of a turn | #172, first commit | A small turn takes 12 to 20 us less (4 to 7%) and 5% less CPU |
| 6 without `ls` | #172, second commit | A `grep` makes 11% fewer system calls. It is about 2% faster in a small project, and 2 to 4% in `rust` and `node` with a warm cache |
| 5, the heap during a trip | #181, open. Ash decides whether the rules allow it | A `read` takes 9% less time and CPU, a `find` 8% and a `grep` 3%. A whole coding turn takes about 1% less CPU, which is within the noise, and 2% less of cielR's own time |
| 5, its price in memory | #181 | Rest is the same. A long answer holds 0.3 MiB more in its first second and nothing more after it, a waiting `bash` 0.02 MiB. The peak of a turn with an image is 0.19 MiB higher, with a file of 4 MB 0.20 MiB |

**Why 1a was dropped.** The rule was that a warm `read` or `ls` had to get faster by more than a second copy of the base differs, on both makes of processor. Run 51920454171 played 5 binaries round by round, with fresh processes 5 times on each runner. The change against the base in us, as the median of 200 rounds:

| Processor | `read`, about 750 us | second copy | `ls`, about 700 us | second copy |
|---|---|---|---|---|
| AMD EPYC 7763 | -21 | -9 | -25 | -1 |
| AMD EPYC 9V74 | -29 | 0 | -22 | +11 |
| Intel Xeon 6975P-C | +49 | +72 | -23 | -79 |

So 1a saves about 25 us on AMD, 3 to 4%. On Intel 2 equal binaries differ by more than that, so the run cannot tell whether it saves anything there. On 1 processor it saves 1% or less of a `read` and 1 to 3% of an `ls`. The estimate was 245 to 285 us. It needs about 70 lines and a second way to log a result.

**What was wrong in the estimate.** The recording showed 200 to 300 us for the third trip. Without the recorder a trip costs about 25 us on AMD. I also think that part of it was hidden: today the client's line goes out while the pool logs the result, and in 1a it goes out after that. I did not prove that part.

**Cold `write` and `edit`.** One run of the tool table had them 0.35 to 0.6 ms slower on Intel with all 3 commits. It was chance. In run 51920454171 all 3 commits differ from the base by +53 us for a cold `write`, and the second copy of the base by +58. For a cold `edit` it is -12 and -11.

## Where the time of a `read` goes

From the last byte of the answer to the first byte of the request, median of 5 rounds, with the recorder's own cost in it:

| | on free processors | all threads on 1 processor |
|---|---|---|
| elapsed | 652 us | 283 us |
| the runtime thread waits for the pool | 456 us | 148 us |
| system calls | 62 | 63 |
| time inside them, without the waits | about 170 us | |

The same work takes 2.3 times as long on free processors. The difference is the way between threads, and it has 2 parts. A processor that slept takes 40 to 140 us to run the woken thread, against 4 us for one that is awake. And the woken thread finds none of its data in its cache, so its own work takes longer too: the append of the result takes about 150 us there and about 40 us on 1 processor. tokio hands each job to the pool thread that slept longest, so the 3 trips of a `read` wake 3 different threads.

The 3 trips of 3 rounds, as wake + work + way back, in us:

| log the call | run the tool | log the result, read the sign-in |
|---|---|---|
| 13 + 14 + 4 | 38 + 117 + 4 | 139 + 141 + 4 |
| 9 + 16 + 65 | 43 + 152 + 6 | 139 + 122 + 37 |
| 7 + 15 + 42 | 30 + 147 + 3 | 140 + 151 + 35 |

The third trip is the dearest, and nobody needs it.

## The marks

| | N needed | 2 twice | S safe, a cheaper way may exist | W wake or switch | C crate or C library | H heap |
|---|---|---|---|---|---|---|
| read, 66 calls | 15 | 6 | 23 | 6 | 13 | 3 |
| small turn, 52 | 14 | 2 | 4 | 20 | 10 | 2 |
| write, 87 | 16 | 31 | 24 | 9 | 5 | 2 |
| edit, 113 | 24 | 46 | 22 | 9 | 9 | 3 |

The counts are of the play on 1 processor. 8 or 9 of the calls marked C are tokio waking a thread while it holds the lock that thread needs, and they are rare on free processors.

What a `write` does beyond a `read`: the sync (514 of its 1,106 us), 3 looks at where its path leads and 2 at where the private paths lead, 1 log line before the change and 1 after it.

What a `grep` does beyond a `read`: 5 calls for each file (open, `fcntl`, read, a read that finds the end, close) and 5 for each folder. 2 of the 5 are not needed in theory: `fcntl` (0.3 us) and the last read (0.4 us).

The smallest `read` I can think of makes about 34 calls: receive, wake the pool, 3 lines to the client, append the call (2), the private paths (about 7 in an ordinary home folder), open, size, read, end, close, append the result (2), the sign-in (4), wake the runtime thread, 1 line to the client, 2 or 3 for the earlier items, send, and the 2 sleeps.

## The small turn, disk against /dev/shm

The 180 us between them are the sync at the end of the turn. "Small turn" in my table ends when the client gets the answer to its prompt, and that answer waits for `turn_end` to be on the disk. In /dev/shm a sync does nothing. Without the sync the 2 are the same. On the owner's ext4 this sync takes 9 to 20 ms.

What can go is around it: 2 trips at the end (log the answer, log the end with the sync), and 4 trips at the start of the next turn: build the prompt, take the lock, read the prefix, read the sign-in. The first 2 of these 4 make no system call at all.

## Ideas, best first

### 1. One trip for an answer that only reads

All calls of the answer are `read`, `grep`, `find`, `ls`. The runtime thread sends the lines `tool_call`, usage and `in_progress`, and then starts 1 job: append the answer, run the tool, append the result, read the sign-in. With 4 calls the others start next to it, and the one that ends last appends all results in the model's order.

- **Saves** 260, 330 and 350 us of the 3 rounds above, so about half of a `read` on free processors, and 30 to 40 us of 283 on 1 processor. About 15 calls and 4 of 6 switches. This is an estimate from the recorded parts.
- **What the client hears:** the same lines in the same order. `tool_call` comes 1 trip earlier than today. `completed` comes after the result is in the log, about 40 us later in the order but earlier on the clock. A long `grep` still shows as running at once.
- **When the append of the answer fails,** the tool does not run, the call ends as failed and the turn fails. Today the client sees no call in that case.
- **When the append of the result fails,** nothing changes: the turn fails after the tool ran, as today.
- **After a crash,** the log has the answer before the tool starts, as today. The order of the lines never changes, and no sync moves.
- **Risk 1, a stop during the tool.** Today the runtime thread writes the result "Operation aborted" while the job runs on. Now the job could write a second result. So 1 flag decides who ends the call, and the loser writes nothing.
- **Risk 2, the lock of the log.** The job must not hold it while the tool runs, because the exit of a background command is logged in between.
- **Risk 3, "kept".** The answer to a steered prompt waits for the append. The job signals that at once when a prompt waits.
- About 150 lines. No difference between Linux and Windows.

### 2. One trip for a `write` or `edit` that nobody has to approve

After the sync the same job looks where the path leads, logs the change, writes the file, logs the result and reads the sign-in. In mode `full` first, then for files of the workspace in mode `auto`.

- **Saves** 2 of 3 trips: about 100 us of 1,106, and more where processors sleep deeply. On the owner's disk that is about 1%, since the sync takes nearly all of it.
- **The order stays:** in the log, synced, then changed.
- **Risk:** the mode can change, or the user can stop, during the sync. Today cielR looks at both after it. So the job looks again after the sync, at a flag both threads can read, and leaves the call to the long way when something changed.
- About 120 lines, on top of `change.rs`.

### 3. The start and the end of a turn

- **End:** answer and `turn_end` in 1 append with 1 sync, when the answer has no calls and no steering waits. Saves 1 trip, 50 to 90 us. A crash can still lose only what it can lose today.
- **Start:** the lock and the prompt need no trip when the thread holds its lock and the prompt has neither an image nor a `/` or `$` command. The sign-in and the prefix share 1 trip. Saves 3 of 4 trips, 100 to 200 us before each prompt's request.
- **Risk:** a steer that arrives in those last 50 us starts a turn of its own, as one that arrives a moment later does today.

### 4. Paths: each question once per call

- **Once per trip.** A `write` resolves the private paths twice and its own path 3 times, an `edit` twice and 4 times. The second look exists because a command can put a link there in between. In 1 trip with nothing between them, 1 look right before the change says the same. Saves 25 to 40 calls, 25 to 40 us of CPU. The sync must stay before that look, not after it.
- **1 call for the whole path (Linux).** `openat2` with `RESOLVE_NO_SYMLINKS` opens a file only if no part of its path is a link, so the path it was given is the real one, and nobody can swap a link between the check and the open, which is possible today. If a part is a link, or a filter or an old kernel refuses the call, the walk of today follows. Saves 1 call for each part of a path, and `fcntl`.
- **Risk:** this is the check that keeps sign-ins closed. It collides with `climb/windows-step`, so it comes after that, and needs its own reader.

### 5. The heap gives nothing back during a trip

Each of these calls has 2 to 4 `madvise`, 7 to 12 us each: 26 us in a `read`. The next step takes the same pages again, with page faults. It could wait until the runtime thread is about to sleep for the network or the client.

- **Risk:** the peak. The heap keeps at most 96 pages either way, but it would reach that more often. This is the same thing as the coding peak of #154. Only with the owner of `heap.rs`, and only if `limits` shows the same peak.

**What came of it (#181, 7f209481 against 6af17fc4).**

- The first version held the pages until the turn waited or ended. During a long answer that was 0.34 MiB more for nothing. Now the heap looks every 12 of its checks, about 700 characters of answer, for held pages that nothing needed, and gives them back.
- The gain of single calls does not carry over to whole turns. The model writes text before its calls, and most of the CPU goes into that text. Measure whole coding turns before you count on a row for 1 tool.
- Giving back more at the start of a wait lowers the memory of that wait, but a request sent again then cost about 30 page faults, against 3. That is memory trimmed before an idle moment, so it is out.
- A heap that knows nothing of turns and waits for 3, 4 or 6 checks in place of 2 does not replace it. 3 and 4 keep nothing for calls with text before them. 6 keeps about 8% of ordinary coding calls, and holds 0.09 to 0.28 MiB more at rest after a short last answer. That is from a model and measured trip lengths, not from a run.
- Large blocks cannot use the held pages, which makes the peak with an image or a large file higher. `climb/keep-large` gives the held pages back before such a block. It is not measured. A turn with such a block in every call would lose the whole gain.

### 6. Small ones, each for itself

- **`ls`** asks `stat` for each entry whether it is a folder. The list of the folder said that already, except for links. Saves 1 call for each entry, about 60 us for 55. A folder that may be listed but not entered then shows its names, where it shows nothing today, so the model sees a difference there.
- **`grep`, `find`:** open without musl's extra `fcntl`. 0.3 us for each file, 2 to 3% of a `grep` here and about 20 ms in `rust`. 10 lines.
- **tokio's timer** wakes its own loop when a new deadline is the earliest: 2 calls, about 3 us, in each request. `before_call` of a `write` starts such a timer although nothing waits. Looking first costs nothing.
- **A read that only finds the end:** `auth.json` could be read with its known size. 0.5 us. For files of the project I would leave it, since a short read is no proof of the end on every file system.

### 7. A sync that does not wait for the journal

A sync after an append changes the size of the file, so ext4 commits its journal. A sync after a write into bytes that were written before only has to write the data. The log could grow in steps of 64 KiB of zeros, with 1 full sync for each step, and be cut to its size at the close. The rule stays as strict: nothing runs before its line is on the disk.

- **Could save** a good part of the 9 to 20 ms for each `write`, `edit`, `bash` and end of a turn on the owner's laptop, which is more than all other ideas together. I am measuring the 2 kinds of sync on the runners now. The number that counts is the one of the owner's disk, and I may not measure there.
- **Risk:** after a crash the log ends in zeros. The loader already drops a last line without an end, and the writer already cuts what lies behind its last line, but a version before that would have to be tested, and so would every other reader of the file. A fork copies them, a backup sees them.

## Asked for, and not worth building

- **No trip at all for a cached file.** The read itself could run on the runtime thread: `openat2` with `RESOLVE_CACHED` and reads with `RWF_NOWAIT` never wait, and cielR would know from the file system's number that it is no network or FUSE disk. But the append cannot. A buffered write on ext4 has no such flag. It waits for the journal, up to 517 ms measured in our own log of attempts, when dirty pages pass their limit, and always on a network disk, and no question beforehand can rule that out. Since the request reads its items from the log, it has to wait for that trip anyway, so the inline read saves no wake once idea 1 is there.
- **Send the request next to the append of the result.** That would leave no wait at all. But a request must not go out when something else changed the log (`contract.md`, "On the native routes the thread's log is its history"), and the append is what finds that out. I would not give that up for 50 us.
- **A pool thread that stays awake.** For a `read` it would have to spin through both gaps, 50 to 100 us each, and longer when the client is slow. That is 100 to 200 us of CPU more for a call that takes about 600, to hide a trip that idea 1 removes. On 1 processor it keeps the runtime thread from running. After idea 1 there is no gap left inside a call. So it is a trick, and not needed.

## Order

1, then 3, 2, 4 (first half) as single commits. 5 and 7 need a decision first. 6 at any time.
