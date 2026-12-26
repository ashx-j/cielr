# What a tool call costs

From the last byte of the model's answer to the first byte of the next request, against the fake provider. Each cell is main (`e46c4e47`) / #154 (`d9c4b68b`) / 0.1.0.

Elapsed ms, warm, 1 call in the answer:

| Tool | `cielr` | `rust` | `node` |
| --- | --- | --- | --- |
| read | 1.01 / 0.88 / 0.99 | 0.99 / 0.80 / 0.82 | 0.53 / 0.51 / 0.58 |
| ls | 0.82 / 0.79 / 0.83 | 1.18 / 1.22 / 1.32 | 0.68 / 0.62 / 0.99 |
| grep | 3.70 / 3.74 / 15 | 450 / 448 / 1348 | 164 / 164 / 573 |
| find | 1.21 / 1.18 / 1.79 | 88 / 89 / 171 | 38 / 38 / 80 |
| write | 1.27 / 1.17 / 1.47 | 1.21 / 1.09 / 1.24 | 1.12 / 1.02 / 1.18 |
| edit | 1.15 / 1.18 / 1.26 | 1.29 / 1.10 / 1.50 | 1.13 / 0.99 / 1.19 |
| bash | 1.48 / 1.47 / 1.71 | 1.43 / 1.43 / 1.70 | 2.24 / 2.16 / 2.25 |

Elapsed ms, warm, 4 calls in the answer:

| Tool | `cielr` | `rust` | `node` |
| --- | --- | --- | --- |
| read | 1.05 / 1.05 / 1.30 | 0.97 / 0.98 / 1.03 | 0.87 / 0.76 / 1.26 |
| ls | 0.98 / 0.98 / 1.03 | 2.66 / 2.76 / 2.87 | 1.66 / 1.53 / 2.16 |
| grep | 5.61 / 5.34 / 32 | 588 / 589 / 3156 | 267 / 272 / 1569 |
| find | 1.94 / 1.79 / 2.73 | 128 / 129 / 249 | 66 / 67 / 124 |
| write | 2.12 / 1.62 / 2.24 | 2.00 / 1.49 / 2.08 | 2.14 / 1.71 / 2.47 |
| edit | 2.35 / 2.01 / 2.70 | 2.33 / 1.71 / 2.45 | 2.77 / 2.24 / 2.84 |
| bash | 4.61 / 4.34 / 5.07 | 4.63 / 4.13 / 5.15 | 6.35 / 6.29 / 7.15 |

CPU ms, warm, 1 call in the answer:

| Tool | `cielr` | `rust` | `node` |
| --- | --- | --- | --- |
| read | 0.66 / 0.68 / 0.82 | 0.57 / 0.54 / 0.76 | 0.57 / 0.60 / 0.83 |
| ls | 0.45 / 0.46 / 0.55 | 0.81 / 0.83 / 0.86 | 0.68 / 0.63 / 0.86 |
| grep | 3.70 / 3.72 / 15 | 450 / 448 / 1338 | 163 / 163 / 567 |
| find | 1.20 / 1.14 / 1.78 | 88 / 89 / 171 | 37 / 37 / 79 |
| write | 0.70 / 0.57 / 0.80 | 0.67 / 0.54 / 0.76 | 0.82 / 0.74 / 0.97 |
| edit | 0.66 / 0.60 / 0.77 | 0.65 / 0.56 / 0.80 | 0.76 / 0.66 / 0.86 |
| bash | 0.57 / 0.48 / 0.77 | 0.52 / 0.42 / 0.70 | 0.75 / 0.63 / 0.81 |

The folders: cielR's own repository (280 files), rust-lang/rust 1.90.0 (55,075 files in 4,163 folders, up to 13 deep) and an app with `node_modules` (37,451 files in 4,576 folders, up to 9 deep).

`tool-table/<folder>.md` has the spread, system calls, thread switches, page faults and the steps of every row.

## Where the time goes, on main

Milliseconds of the traced plays, 1 warm call in `node`. An AMD runner played all but `grep` and `find`, which an Intel one played:

| Tool | parse | dispatch | wake | paths | work | command | log | sync | lines | request | cpu wait | All |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| read | 0.01 | 0.10 | 0.06 | 0.23 | 0.06 | 0.00 | 0.09 | 0.00 | 0.03 | 0.18 | 0.00 | 0.78 |
| ls | 0.01 | 0.11 | 0.06 | 0.22 | 0.44 | 0.00 | 0.11 | 0.00 | 0.02 | 0.13 | 0.00 | 1.12 |
| grep | 0.02 | 0.15 | 0.49 | 0.10 | 398.02 | 0.00 | 0.10 | 0.00 | 0.06 | 0.17 | 0.06 | 399.17 |
| find | 0.06 | 0.14 | 0.40 | 0.13 | 67.37 | 0.00 | 0.11 | 0.00 | 0.04 | 0.14 | 0.00 | 68.39 |
| write | 0.01 | 0.16 | 0.14 | 0.43 | 0.09 | 0.00 | 0.14 | 0.34 | 0.03 | 0.18 | 0.00 | 1.54 |
| edit | 0.00 | 0.17 | 0.13 | 0.49 | 0.27 | 0.00 | 0.09 | 0.27 | 0.04 | 0.11 | 0.00 | 1.55 |
| bash | 0.04 | 0.12 | 0.12 | 0.00 | 0.66 | 1.59 | 0.07 | 0.28 | 0.02 | 0.09 | 0.00 | 2.96 |

- `grep` and `find` in a large folder: over 99% is the walk itself, on 1 of 4 CPUs. In `rust`, a `grep` opens 59,248 files and calls `fcntl`, `read` (about twice) and `close` on each. 4 greps in 1 answer each walk the whole folder again.
- `read`: the file itself takes 0.05 ms of about 0.8 to 1.2 traced. The rest is path checks (0.12 to 0.23), the next request (0.14 to 0.18), handing work to the pool (0.10), the log (0.1) and waiting for woken threads.
- Waiting for woken threads takes 0.06 ms of a `read` on the AMD runner and 0.4 to 0.7 ms on the Intel ones, whose sleeping CPUs wake slowly. It grows with each trip to the thread pool. `read` and `ls` make 3 trips (log the call, run the tool, log the result), `write` and `edit` 7. A `read` waits for the first trip although its log line needs no sync, so logging the call and running it could share a trip.
- `write` and `edit`: path checks are the largest part of cielR's own work (0.22 to 0.49 ms, and 0.8 to 2.0 with 4 calls), with 81 to 91 `readlink` calls that resolve the same private folders again. The sync takes 0.15 to 0.35 ms here. On the ext4 disk of homeserver it takes nearly all of 9 to 20 ms.
- `bash`: 44 to 54% is the command, so bash's own start. cielR's part of the start takes 0.44 to 0.66 ms.

## #154 against main

Warm, median change in cielr / rust / node. A star means that the 90% range leaves out 0.

| Tool | 1 call, elapsed | 1 call, CPU | 4 calls, elapsed | 4 calls, CPU |
| --- | --- | --- | --- | --- |
| read | -13%\* / -19%\* / -3% | +3% / -4% / +4% | -0% / +0% / -13%\* | -7% / -8% / -14% |
| ls | -3% / +4% / -9% | +2% / +2% / -7% | +0% / +3% / -7% | -10% / +13% / -7% |
| grep | +1% / -0% / -0% | +1% / -0% / +0% | -5% / +0% / +2%\* | +6% / +0% / +2%\* |
| find | -3% / +1%\* / -1% | -5%\* / +1%\* / -1% | -8% / +1%\* / +2% | -8% / +2% / +3% |
| write | -8% / -11%\* / -9%\* | -18%\* / -20%\* / -9%\* | -24%\* / -26%\* / -20%\* | -23%\* / -29%\* / -20%\* |
| edit | +2% / -15%\* / -13%\* | -10%\* / -13%\* / -13%\* | -14%\* / -27%\* / -19%\* | -22%\* / -25%\* / -22%\* |
| bash | -1% / +0% / -4%\* | -16%\* / -19%\* / -16%\* | -6%\* / -11%\* / -1% | -19%\* / -34%\* / -17%\* |

A `write` makes 94 system calls instead of 156, an `edit` 111 instead of 172, a `bash` 262 instead of 282. The thread switches of a `write` or `edit` fall from 22 to 14, those of a `bash` from 18 to 12.

## The cold cache

The cache of the whole machine is dropped before each call.

Elapsed ms, cold, 1 call in the answer:

| Tool | `cielr` | `rust` | `node` |
| --- | --- | --- | --- |
| read | 2.12 / 1.83 / 1.78 | 2.22 / 1.90 / 1.77 | 5.14 / 4.22 / 3.78 |
| ls | 4.72 / 4.58 / 4.73 | 5.79 / 5.72 / 6.11 | 10 / 9.90 / 12 |
| grep | 143 / 72 / 88 | 6451 / 6527 / 8112 | 4605 / 4585 / 4551 |
| find | 85 / 58 / 14 | 634 / 641 / 764 | 468 / 470 / 528 |
| write | 2.59 / 2.13 / 2.10 | 1.83 / 1.52 / 1.49 | 2.36 / 2.05 / 2.42 |
| edit | 1.89 / 1.66 / 1.43 | 1.75 / 1.49 / 1.33 | 3.12 / 2.66 / 2.45 |
| bash | 19 / 18 / 20 | 18 / 19 / 18 | 10 / 10 / 10 |

Elapsed ms, cold, 4 calls in the answer:

| Tool | `cielr` | `rust` | `node` |
| --- | --- | --- | --- |
| read | 2.80 / 2.91 / 2.68 | 2.92 / 2.86 / 2.80 | 5.45 / 5.46 / 5.47 |
| ls | 4.98 / 5.06 / 5.03 | 7.38 / 7.51 / 8.82 | 14 / 14 / 16 |
| grep | 121 / 241 / 343 | 8048 / 7905 / 11396 | 4377 / 4551 / 5437 |
| find | 14 / 11 / 12 | 847 / 731 / 950 | 496 / 496 / 580 |
| write | 3.44 / 3.01 / 3.00 | 2.79 / 2.20 / 2.49 | 3.99 / 3.30 / 3.45 |
| edit | 3.52 / 2.87 / 3.02 | 3.03 / 2.68 / 2.78 | 5.34 / 4.65 / 4.83 |
| bash | 22 / 22 / 23 | 22 / 21 / 23 | 15 / 14 / 15 |

A small cold `edit` takes 27 to 32% longer on main than on 0.1.0 in all 3 folders, and a cold `read` 19 to 36% longer. There were 5 rounds for each, and main always played first, so this is a hint and not a proof. Main has 15 to 35 more page faults in such an `edit`. `grep` and `find` in `cielr` vary by 10 times between rounds, so their cold numbers there compare nothing.

## How it was measured

- GitHub's runners with 4 CPUs, ext4, Linux 7.0. `read`, `ls`, `write`, `edit` and `bash`: run 51902191680, 30 warm and 5 cold rounds. `grep` and `find`: run 51897663897, 12 warm rounds (7 in `rust`) and 3 cold ones. Both runs got different machines, so compare binaries within a row and not rows of different tools.
- The release binaries of CI give time, CPU, switches and faults. A second play of builds with frame pointers under `perf` gives system calls and steps. It is slower, up to 3 times for `grep`, so only its shares count.
- The first run's `read` and `ls` are thrown away. Its cold rounds had pushed files out of the cache that the next binary then read "warm".
- Not measured: approvals (the thread runs in full mode), MCP servers, Windows, other file systems. Each binary plays in its own process and always in the same order.

To play it again: `run.sh tools` on `climb/lab`, see COMMON.md there.
