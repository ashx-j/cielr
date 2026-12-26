# What a tool call costs

From the last byte of the model's answer to the first byte of the next request, against the fake provider. Each cell is main (`e46c4e47`) / #154 (`d9c4b68b`) / 0.1.0. All numbers are from run 51907803368, in which every round plays all 3 binaries, in turned order every other time.

Elapsed ms, warm, 1 call in the answer:

| Tool | `cielr` | `rust` | `node` |
| --- | --- | --- | --- |
| read | 0.65 / 0.67 / 0.93 | 0.91 / 0.88 / 0.97 | 0.74 / 0.77 / 0.94 |
| ls | 0.72 / 0.64 / 0.78 | 1.33 / 1.52 / 1.46 | 0.87 / 0.85 / 1.29 |
| grep | 3.03 / 2.98 / 14 | 231 / 232 / 779 | 208 / 211 / 847 |
| find | 1.10 / 1.05 / 1.51 | 63 / 65 / 123 | 51 / 52 / 105 |
| write | 1.38 / 1.30 / 1.50 | 1.27 / 1.25 / 1.34 | 1.62 / 1.50 / 1.78 |
| edit | 1.26 / 1.11 / 1.26 | 1.20 / 1.05 / 1.36 | 1.78 / 1.67 / 1.94 |
| bash | 2.04 / 1.96 / 2.30 | 1.52 / 1.45 / 1.66 | 2.65 / 2.53 / 2.81 |

Elapsed ms, warm, 4 calls in the answer:

| Tool | `cielr` | `rust` | `node` |
| --- | --- | --- | --- |
| read | 1.20 / 1.12 / 1.89 | 1.00 / 0.94 / 1.33 | 1.22 / 1.18 / 1.78 |
| ls | 1.09 / 1.07 / 1.23 | 2.74 / 2.70 / 2.80 | 1.73 / 1.56 / 2.45 |
| grep | 4.79 / 5.29 / 34 | 392 / 396 / 2198 | 348 / 348 / 2416 |
| find | 2.11 / 1.98 / 2.44 | 112 / 118 / 196 | 86 / 89 / 169 |
| write | 2.69 / 2.20 / 2.84 | 2.04 / 1.54 / 2.26 | 2.93 / 2.39 / 3.20 |
| edit | 2.95 / 2.42 / 3.15 | 2.36 / 1.97 / 2.65 | 4.11 / 3.57 / 4.36 |
| bash | 5.90 / 5.52 / 6.68 | 4.53 / 4.37 / 5.30 | 6.74 / 6.28 / 7.64 |

CPU ms, warm, 1 call in the answer:

| Tool | `cielr` | `rust` | `node` |
| --- | --- | --- | --- |
| read | 1.02 / 1.06 / 1.48 | 0.73 / 0.74 / 0.99 | 0.97 / 1.01 / 1.33 |
| ls | 0.66 / 0.62 / 0.75 | 0.97 / 1.01 / 1.15 | 0.83 / 0.81 / 1.07 |
| grep | 2.99 / 2.96 / 14 | 231 / 232 / 769 | 208 / 211 / 840 |
| find | 1.05 / 1.03 / 1.49 | 62 / 64 / 122 | 51 / 52 / 105 |
| write | 0.93 / 0.86 / 1.14 | 0.74 / 0.64 / 0.84 | 1.13 / 1.01 / 1.39 |
| edit | 0.86 / 0.81 / 0.99 | 0.70 / 0.58 / 0.79 | 1.07 / 0.94 / 1.31 |
| bash | 0.76 / 0.71 / 1.06 | 0.60 / 0.52 / 0.73 | 0.98 / 0.80 / 1.19 |

The folders: cielR's own repository (280 files), rust-lang/rust 1.90.0 (55,075 files in 4,163 folders, up to 13 deep) and an app with `node_modules` (37,451 files in 4,576 folders, up to 9 deep). Each had a machine of its own, so compare the binaries and not the folders.

`tool-table/<folder>.md` has the spread, system calls, thread switches, page faults and the steps of every row.

## Where the time goes, on main

Milliseconds of the traced plays, 1 warm call in `node`:

| Tool | parse | dispatch | wake | paths | work | command | log | sync | lines | request | cpu wait | All |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| read | 0.01 | 0.11 | 0.08 | 0.18 | 0.07 | 0.00 | 0.11 | 0.00 | 0.04 | 0.22 | 0.00 | 0.81 |
| ls | 0.02 | 0.12 | 0.09 | 0.17 | 0.31 | 0.00 | 0.10 | 0.00 | 0.03 | 0.14 | 0.00 | 1.01 |
| grep | 0.01 | 0.15 | 0.10 | 0.17 | 590.70 | 0.00 | 0.13 | 0.00 | 0.06 | 0.17 | 0.04 | 591.53 |
| find | 0.06 | 0.15 | 0.10 | 0.21 | 98.21 | 0.00 | 0.12 | 0.00 | 0.04 | 0.13 | 0.05 | 99.06 |
| write | 0.02 | 0.18 | 0.20 | 0.33 | 0.08 | 0.00 | 0.16 | 0.65 | 0.04 | 0.24 | 0.00 | 1.92 |
| edit | 0.01 | 0.21 | 0.18 | 0.39 | 0.36 | 0.00 | 0.13 | 0.51 | 0.06 | 0.16 | 0.00 | 2.02 |
| bash | 0.06 | 0.15 | 0.16 | 0.00 | 0.68 | 1.35 | 0.10 | 0.54 | 0.03 | 0.11 | 0.00 | 3.17 |

- `grep` and `find` in a large folder: over 99% is the walk itself, on 1 of 4 CPUs. In `rust`, a `grep` opens 59,248 files and calls `fcntl`, `read` (about twice) and `close` on each. 4 greps in 1 answer each walk the whole folder again.
- `read`: the file itself takes 0.05 to 0.08 ms of about 0.8 to 0.9 traced. The next request takes 0.16 to 0.25, the path checks 0.12 to 0.18, the pool 0.10, the log about 0.1. The rest is waiting for woken threads.
- `write` and `edit`: path checks are the largest part of cielR's own work (0.22 to 0.39 ms), with 81 to 91 `readlink` calls that resolve the same private folders again. The sync takes 0.15 to 0.65 ms here, and nearly all of 9 to 20 ms on homeserver's ext4 disk.
- `bash`: 43 to 46% is the command, so bash's own start. cielR's part of the start takes 0.45 to 0.68 ms.

## #154 against main

Warm, median change in cielr / rust / node. A star means that the 90% range leaves out 0.

| Tool | 1 call, elapsed | 1 call, CPU | 4 calls, elapsed | 4 calls, CPU |
| --- | --- | --- | --- | --- |
| read | +3% / -3% / +4% | +4% / +1% / +4% | -6%\* / -6% / -3% | -8% / -3% / -10%\* |
| ls | -12%\* / +15%\* / -2% | -7%\* / +4%\* / -3% | -1% / -1% / -10%\* | -4% / +3% / -6%\* |
| grep | -2% / +0%\* / +1%\* | -1% / +1%\* / +1%\* | +11% / +1% / +0%\* | -0% / +1% / -0% |
| find | -4% / +3%\* / +2%\* | -2% / +3%\* / +2%\* | -6% / +5% / +4% | +3% / +5%\* / +2% |
| write | -6%\* / -2% / -7%\* | -7%\* / -14%\* / -11%\* | -18%\* / -24%\* / -19%\* | -14%\* / -19%\* / -19%\* |
| edit | -12%\* / -13%\* / -6%\* | -6%\* / -16%\* / -12%\* | -18%\* / -17%\* / -13%\* | -18%\* / -23%\* / -16%\* |
| bash | -4%\* / -4%\* / -4%\* | -7%\* / -12%\* / -18%\* | -6%\* / -4% / -7%\* | -20%\* / -23%\* / -22%\* |

The +15% of `ls` in `rust` comes from the AWS machine, whose slow wakes make single calls vary. Its traced play has #154 ahead there, 1.18 against 1.39 ms, so I take it for noise.

## Trips to the thread pool

A trip wakes a pool thread and then the main thread. Both nearly always sleep. The time is what the next request waited for woken threads in total, on #154, traced, in ms of the whole call.

| Tool | Trips, main / #154 / 0.1.0 | Azure, Xeon 8370C | Azure, Xeon 8573C | AWS, Xeon 6975P-C |
| --- | --- | --- | --- | --- |
| read | 3 / 3 / 6 | 0.09 of 0.84 | 0.07 of 0.79 | 0.40 of 0.97 |
| read x4 | 6 / 6 / 15 | 0.19 of 1.38 | 0.09 of 1.25 | 0.25 of 1.08 |
| ls | 3 / 3 / 6 | 0.09 of 0.88 | 0.08 of 0.93 | 0.22 of 1.18 |
| ls x4 | 6 / 6 / 13 | 0.10 of 1.38 | 0.11 of 2.00 | 0.39 of 3.25 |
| write | 7 / 3 / 11 | 0.12 of 1.38 | 0.14 of 1.76 | 0.31 of 1.19 |
| write x4 | 25 / 9 / 37 | 0.23 of 2.62 | 0.25 of 2.97 | 0.38 of 1.99 |
| edit | 7 / 3 / 11 | 0.12 of 1.32 | 0.12 of 1.83 | 0.43 of 1.23 |
| edit x4 | 25 / 9 / 35 | 0.27 of 3.06 | 0.28 of 4.06 | 0.46 of 2.34 |
| bash | 5 / 2 / 9 | 0.10 of 2.60 | 0.11 of 3.06 | 0.09 of 1.73 |
| bash x4 | 17 / 5 / 30 | 0.24 of 7.43 | 0.26 of 8.53 | 0.21 of 5.63 |

The 3 trips of a `read` or `ls` log the call, run the tool and log the result. In #154, those of a `write` or `edit` log the call, look where its path lands, and do the rest.

`climb/wakes.rs` copies such trips without cielR, 7 in a row after a pause of 10 ms. The waits of 1 trip, both wakes together, in us:

| Machine | First trip | Later trips | On 1 CPU |
| --- | --- | --- | --- |
| Azure, AMD EPYC 9V45 | 19 to 22 | 16 to 17 | 6 to 8 |
| Azure, AMD EPYC 7763 | 34 | 24 to 27 | 10 to 13 |
| Azure, Xeon 8370C and 8573C | 31 | 21 to 23 | 3 to 5 |
| AWS, Xeon 6975P-C | 47 | 23 to 34 | 2 to 4 |
| homeserver, i7-5500U | 70 to 78 | 30 to 58 | 17 to 20 |

- On AWS, 1 of 10 wakes in the first 3 trips takes 150 to 180 us, so a single call varies by 0.3 ms. On homeserver 1 of 10 takes over 60 to 80 us.
- What a trip less saved, #154 against main, traced: 15 to 20 us of waiting and 3 to 23 us of the turn's loop and the pool on Azure. On AWS it saved 8 to 21 us of the loop, but mostly nothing of the waiting, because the slow wakes there are the first ones after the pause, and those stay.
- On homeserver nobody traced cielR, since `perf` needs root. The probe says about 50 us of waiting for each trip less.

## The cold cache

The page cache of the whole machine is dropped before each call.

Elapsed ms, cold, 1 call in the answer:

| Tool | `cielr` | `rust` | `node` |
| --- | --- | --- | --- |
| read | 3.10 / 3.10 / 2.98 | 2.72 / 2.59 / 2.31 | 6.72 / 6.89 / 6.28 |
| ls | 4.53 / 4.47 / 4.32 | 5.29 / 5.58 / 5.60 | 13 / 13 / 12 |
| grep | 55 / 52 / 65 | 4165 / 4055 / 4447 | 8565 / 8533 / 9289 |
| find | 9.09 / 9.23 / 10 | 357 / 361 / 425 | 1003 / 1011 / 1062 |
| write | 2.84 / 2.71 / 2.65 | 2.63 / 2.40 / 1.78 | 4.34 / 4.30 / 3.19 |
| edit | 3.24 / 2.77 / 2.60 | 2.35 / 2.01 / 1.94 | 5.18 / 5.08 / 3.93 |
| bash | 10 / 9.95 / 9.91 | 17 / 17 / 17 | 17 / 16 / 16 |

Elapsed ms, cold, 4 calls in the answer:

| Tool | `cielr` | `rust` | `node` |
| --- | --- | --- | --- |
| read | 4.41 / 4.10 / 4.48 | 4.16 / 4.15 / 3.56 | 8.87 / 8.80 / 8.59 |
| ls | 5.01 / 4.79 / 4.97 | 7.78 / 7.12 / 8.20 | 28 / 31 / 28 |
| grep | 60 / 60 / 83 | 4137 / 4149 / 5639 | 10157 / 10135 / 11806 |
| find | 12 / 10 / 12 | 426 / 441 / 541 | 1106 / 1121 / 1302 |
| write | 4.36 / 3.73 / 3.91 | 3.43 / 3.14 / 3.08 | 5.96 / 5.13 / 5.13 |
| edit | 5.41 / 4.86 / 5.04 | 4.03 / 4.04 / 3.27 | 8.53 / 8.26 / 7.68 |
| bash | 15 / 14 / 16 | 21 / 20 / 22 | 21 / 20 / 21 |

**The small cold calls are slower on main than on 0.1.0.** Run 51904442213 with 40 cold rounds, elapsed, in cielr / rust / node: `read` +18 / +2 / +5%, `edit` +14 / +7 / +20%, `write` +19 / +6 / +10%. The `+2%` is not certain. With the 20 cold rounds of this run, `edit` is +25 / +21 / +32%.

Main keeps the history in the session log instead of its memory (#134), and the dropped cache holds that log. So the next request makes 1 more trip and reads the log from the disk with `preadv2` and `pread64`, into fresh memory. That explains the 50 or so extra page faults. No fault in the traced cold calls of `read` and `edit` hit cielR's own program, so neither the function order nor reading ahead plays a part.

**The warm `read` is not slower.** In 200 rounds it takes 24 to 29% less time than on 0.1.0. The +20% of an earlier run came from an AWS machine. On such a machine again, with the order turned, it is -7% (-24 to +8).

## How it was measured

- GitHub's runners with 4 CPUs, ext4, Linux 7.0. 60 warm and 20 cold rounds, for `grep` and `find` 8 and 3.
- The release binaries of CI give time, CPU, switches and faults. A second play of builds with frame pointers under `perf` gives system calls, steps and waits. It is slower, up to 3 times for `grep`, so only its shares count.
- Not measured: approvals (the thread runs in full mode), MCP servers, Windows, other file systems, and how much later the last byte of a long thread's request leaves with a cold log.

To play it again: `run.sh tools` on `climb/lab`, see COMMON.md there.
