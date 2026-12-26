# cielR on a real Windows PC

The first numbers from a PC that somebody uses, with NTFS and Defender on. Until now all Windows numbers came from GitHub's runners. The scripts are `climb/win/pc.py`, `oddpaths.py`, `certs.py` and `pcpatch.py` on `climb/lab`.

- Release builds of 0.1.0 (`61688f2e`), main (`2d2803fa`), `climb/s6` (`777261b1`) and `climb/windows-step` (`c547db10`, base `cce9b779`), all linked by MinGW's gcc and not by zig. s6 is built with Rust 1.100.1, the others with 1.99.1.
- They are `fake-endpoint` builds that ask Windows about the certificate as the shipped binary does, and then take the lab's one for localhost.
- cielR talks over named pipes with buffers of 64 KiB, as Node makes them. Nothing is pinned to a processor. The binaries play in turns. Every number is a median.
- There are no cold plays and no traces, since both need an administrator. Where the time goes comes from single commits, from the clocks of the fake server and from probes without cielR.

## Starts and turns

| | 0.1.0 | main | s6 |
| --- | --- | --- | --- |
| process start until `initialize` is answered | 13.65 | 13.69 | 13.74 |
| first prompt until its request | 29.65 | 20.49 | 20.09 |
| process start until the first request | 52.14 | 43.35 | 43.03 |
| the same, resuming a short thread | 42.78 | 38.21 | 38.44 |
| a later prompt until its request | 0.39 | 0.37 | 0.50 |
| CPU of a turn without tools | 2.38 | 2.29 | 2.39 |

All in ms.

| | 0.1.0 | main | s6 | windows-step |
| --- | --- | --- | --- | --- |
| process start until the first request, resuming a long thread, ms | 61 | 55 | 55 | 54 |
| CPU of that, ms | 39 | 31 | 30 | 29 |
| CPU of a coding turn, ms | 203 | 181 | 147 | 102 |
| CPU of a turn with every tool, ms | 108 | 94 | 77 | 39 |
| CPU of a coding turn in a long thread, ms | 205 | 171 | 137 | 98 |
| CPU of 30 turns in a row, ms | 958 | 734 | 631 | 521 |
| file and folder calls of a coding turn | 26696 | 25168 | 16812 | 9813 |

## Memory at rest

| MiB, private bytes / own working set / working set | 0.1.0 | main | s6 | windows-step |
| --- | --- | --- | --- | --- |
| after a start | 1.3 / 0.9 / 6.8 | 1.2 / 0.8 / 6.6 | 1.2 / 0.8 / 6.6 | 1.2 / 0.8 / 6.6 |
| after a coding turn | 3.9 / 3.1 / 15.4 | 4.0 / 3.1 / 14.7 | 3.9 / 3.0 / 14.6 | 3.9 / 3.0 / 14.6 |
| a long thread, resumed | 5.1 / 4.2 / 15.5 | 3.6 / 2.8 / 13.9 | 3.5 / 2.6 / 13.9 | 3.6 / 2.7 / 13.9 |
| a long thread after a coding turn | 5.9 / 4.9 / 17.3 | 4.3 / 3.2 / 14.8 | 4.0 / 3.1 / 14.8 | 4.1 / 3.1 / 14.7 |
| each of 5 open threads | 3.3 / 2.6 / 14.2 | 3.2 / 2.5 / 14.0 | 3.2 / 2.5 / 14.0 | 3.1 / 2.5 / 14.0 |

The working set counts pages of the program and of Windows' libraries that other processes share.

## Tools

From the end of the model's answer to the next request, elapsed ms (CPU ms). `small` is cielR's repository, `rust` is rust-lang/rust 1.90.0 with 55,000 files.

`small`:

| Tool | 0.1.0 | main | s6 |
| --- | --- | --- | --- |
| read | 3.5 (3.5) | 3.3 (3.4) | 2.4 (2.5) |
| ls | 4.9 (4.7) | 4.0 (4.0) | 3.0 (3.0) |
| grep | 25.4 (25.4) | 16.1 (16.1) | 15.4 (15.4) |
| find | 9.1 (9.1) | 6.1 (6.1) | 5.0 (4.9) |
| write | 9.3 (7.5) | 9.2 (7.4) | 5.9 (4.2) |
| edit | 9.0 (7.6) | 9.2 (7.4) | 6.2 (4.5) |
| bash | 55.6 (17.2) | 54.2 (17.0) | 53.0 (16.4) |
| read x4 | 10.2 (12.4) | 5.0 (15.1) | 3.3 (9.4) |
| ls x4 | 11.6 (17.9) | 5.9 (18.6) | 4.1 (12.4) |
| grep x4 | 36.6 (116) | 22.4 (80.1) | 20.7 (75.1) |
| find x4 | 16.6 (37.8) | 8.5 (28.0) | 7.0 (21.9) |
| write x4 | 29.0 (26.7) | 28.2 (26.2) | 16.6 (14.6) |
| edit x4 | 31.0 (28.7) | 30.6 (28.3) | 19.0 (16.8) |
| bash x4 | 214 (67.4) | 212 (67.1) | 209 (64.8) |

`rust`:

| Tool | 0.1.0 | main | s6 |
| --- | --- | --- | --- |
| read | 3.5 (3.6) | 3.4 (3.5) | 2.2 (2.3) |
| ls | 6.0 (5.9) | 5.0 (5.0) | 4.2 (4.2) |
| grep | 2874 (2864) | 2365 (2347) | 2372 (2345) |
| find | 650 (647) | 375 (375) | 387 (386) |
| write | 8.8 (7.1) | 8.9 (6.9) | 5.9 (4.0) |
| edit | 10.1 (8.0) | 9.4 (7.8) | 6.4 (4.7) |
| bash | 54.3 (16.5) | 53.6 (16.6) | 53.8 (16.2) |
| read x4 | 10.0 (12.3) | 5.1 (15.1) | 3.4 (9.5) |
| ls x4 | 18.1 (27.6) | 10.7 (25.8) | 10.5 (21.4) |
| grep x4 | 3664 (14384) | 3011 (11754) | 3041 (11897) |
| find x4 | 810 (3000) | 437 (1697) | 431 (1678) |
| write x4 | 28.3 (26.3) | 27.1 (25.6) | 15.0 (13.8) |
| edit x4 | 31.3 (28.9) | 31.1 (28.9) | 18.5 (16.6) |
| bash x4 | 210 (65.3) | 209 (65.7) | 207 (63.2) |

## `climb/windows-step`, commit by commit

Each column has the commits left of it too. `small`:

| Tool | base | e176f3c5 | bf88ac73 | 9e61b348 | 6ce508e6 | c547db10 |
| --- | --- | --- | --- | --- | --- | --- |
| read | 2.1 (2.2) | 1.2 (1.3) | 1.2 (1.3) | 1.2 (1.3) | 1.2 (1.3) | 1.1 (1.2) |
| ls | 2.8 (2.8) | 1.9 (1.9) | 1.9 (1.9) | 1.9 (1.9) | 1.9 (1.9) | 1.8 (1.8) |
| grep | 14.3 (14.3) | 13.6 (13.6) | 13.2 (13.2) | 13.3 (13.2) | 13.5 (13.4) | 13.1 (13.1) |
| find | 4.5 (4.5) | 4.0 (4.0) | 3.7 (3.7) | 3.7 (3.7) | 3.7 (3.7) | 3.2 (3.3) |
| write | 5.7 (3.8) | 4.1 (2.1) | 4.0 (2.2) | 4.0 (2.1) | 4.0 (2.2) | 4.1 (2.2) |
| edit | 5.8 (4.3) | 3.7 (2.1) | 3.7 (2.1) | 3.6 (2.1) | 3.7 (2.1) | 3.6 (2.1) |
| bash | 48.0 (15.3) | 49.1 (15.4) | 54.0 (20.1) | 36.3 (2.7) | 35.9 (2.7) | 35.9 (2.9) |
| read x4 | 3.2 (9.1) | 2.0 (5.0) | 2.0 (4.9) | 2.0 (4.8) | 2.0 (4.9) | 2.1 (5.0) |
| ls x4 | 4.1 (12.0) | 2.8 (7.7) | 3.0 (8.1) | 2.8 (7.7) | 2.9 (8.1) | 2.8 (7.9) |
| grep x4 | 19.6 (72.1) | 19.1 (69.8) | 18.7 (68.0) | 18.6 (67.6) | 18.8 (68.2) | 18.5 (66.1) |
| find x4 | 6.1 (20.3) | 5.5 (17.2) | 5.0 (16.2) | 5.0 (16.2) | 5.0 (16.1) | 4.7 (14.4) |
| write x4 | 15.2 (13.5) | 8.6 (7.0) | 8.6 (7.0) | 8.6 (7.0) | 8.6 (7.0) | 8.6 (6.9) |
| edit x4 | 18.2 (16.5) | 9.0 (7.4) | 8.7 (7.1) | 8.5 (6.9) | 8.5 (6.9) | 8.5 (7.0) |
| bash x4 | 193 (62.5) | 193 (62.8) | 213 (82.3) | 137 (9.0) | 137 (8.9) | 138 (9.0) |

`rust`:

| Tool | base | 6ce508e6 | c547db10 |
| --- | --- | --- | --- |
| grep | 2608 (2566) | 2589 (2554) | 2477 (2441) |
| find | 374 (374) | 349 (349) | 254 (253) |
| grep x4 | 3131 (12193) | 3064 (11910) | 2961 (11475) |
| find x4 | 415 (1631) | 386 (1513) | 289 (1126) |

| | base | e176f3c5 | bf88ac73 | 9e61b348 | 6ce508e6 | c547db10 |
| --- | --- | --- | --- | --- | --- | --- |
| CPU of a coding turn, ms | 150 | 121 | 120 | 104 | 104 | 104 |
| CPU of a turn with every tool, ms | 79 | 67 | 67 | 40 | 40 | 39 |
| file and folder calls of a coding turn | 17068 | 10114 | 9936 | 9844 | 9860 | 9901 |
| page faults of a turn with every tool | 13212 | 13286 | 13290 | 908 | 924 | 926 |

- `e176f3c5` resolves a path at once. It brings nearly all of the gain of `read`, `ls`, `write` and `edit`, most of all with 4 changes in 1 answer.
- `bf88ac73` checks the path of the open file. It costs no measurable time in the file tools. `bash` took 5 ms more with it, in both plays, with 1.5 times the page faults. I did not find out why. `9e61b348` removes the code that causes the faults, so it should not ship without that commit.
- `9e61b348` resumes a child without a list of all threads of the PC. `bash true` then takes as long as Git's bash alone, so nothing of cielR's is left to save there.
- `6ce508e6` checks a certificate on the pool. No time changes, as expected: it keeps other sessions going during the check.
- `c547db10` folds the private names once per search. It is the largest gain for `find` in a large folder.

The swap tests of `bf88ac73` find a broken check on Windows. Without the comparison of the folder's real path both fail: a private file is read, and files are made outside of the project. When only the last name may be a link, the test of the changes fails. The intact code passes.

`oddpaths.py` plays `read`, `ls`, `grep`, `find`, `edit` and `write` on a file inside of the project, one outside and one in cielR's own folder, named plainly, through a junction, a `subst` drive, `\\?\` and an 8.3 name, in all 4 modes, and with a working folder named in each of these ways. Base and head do the same in all 440 cases, and so do main and s6. cielR's own folder stays closed in every one.

## Where the time goes

**The first request after a start, 20 ms.** The fake server sees each step:

| Step | ms |
| --- | --- |
| look up the name (`localhost`), against an address without a name | 3.1 |
| all else until the connection stands | 2.4 |
| TLS and the first check of a certificate | 14.5 |
| until the request is there | 0.1 to 0.5 |

0.1.0 takes 10 ms more before it connects. The certificate check is Windows' own: in a program without cielR, the first check of a public website's chain takes 15 ms and each later one 0.5 ms. So every new process pays it once.

**A start, 14 ms.** Until `initialize` is answered, all versions take the same. Windows' own `cmd /c exit` takes 20 ms from start to exit, and `cielr --version` 16 ms, so little of it is cielR's.

**`bash`.** Git's `bin/bash.exe` is a launcher that starts `usr/bin/bash.exe`. `true` takes 36 ms through it and 27 ms without it. Up to `9e61b348`, cielR adds 12 to 17 ms, nearly all CPU, with over 6,000 page faults. That was the list of all threads.

**`write` and `edit`.** A sync takes 0.5 or 1.8 ms on this disk, and most writes get the slow one. With `e176f3c5` about 2 ms of a `write` are CPU and the rest is mostly this wait.

**`grep` in a large folder.** Opening, reading and closing the 55,000 files takes 1.9 s in a program that does nothing else (open 1.1, read 0.6, close 0.2), of 2.5 s for a `grep`. The scanner uses 1.0 to 1.2 s of CPU at the same time.

## The disk and the virus scanner

| | ms | Middle half | Scanner's CPU, ms |
| --- | --- | --- | --- |
| append 300 bytes | 0.00 | 0.00 to 0.00 | 0.00 |
| append 300 bytes and sync | 1.34 | 0.48 to 1.80 | 0.05 |
| append 4096 bytes | 0.00 | 0.00 to 0.01 | 0.01 |
| append 4096 bytes and sync | 0.59 | 0.48 to 1.78 | 0.10 |
| append 65536 bytes | 0.01 | 0.01 to 0.02 | 0.00 |
| append 65536 bytes and sync | 1.84 | 1.79 to 2.06 | 0.06 |
| make an empty file | 0.16 | 0.15 to 0.19 | 0.08 |
| make a file of 5 KB | 0.22 | 0.21 to 0.26 | 0.47 |
| read it the first time | 5.38 | 4.99 to 5.89 | 5.65 |
| read it again | 0.06 | 0.06 to 0.06 | 0.02 |
| make a file of 5 KB, sync and rename it | 2.41 | 2.33 to 2.56 | 1.57 |
| start a program that is new on the disk | 207.03 | 204.66 to 219.98 | 227.26 |
| start the same ones again | 16.50 | 15.92 to 16.91 | 23.79 |
| start Git's bash with `true` | 35.76 | 34.63 to 36.83 | 36.70 |
| start usr/bin/bash with `true` | 26.59 | 25.57 to 27.93 | 27.46 |
| start cmd with `exit` | 20.49 | 19.53 to 21.07 | 22.35 |

- A file of 5 KB takes 5.4 ms to open and read for the first time after it was written, and 0.06 ms after that. The scanner's CPU in the first case is as long as the wait. This was text that no compressor can shrink, so it may be a slow case.
- A program that is new on the disk takes 0.2 s to start once. So the first start after each update of cielR does too.
- While the tests ran, the scanner used about 1.4 processors by itself.

## The questions of the first day, answered

**The 0.13 ms from a prompt to its request come from #160**, not from Rust 1.100.1. main and every merge up to #158 need 0.44 to 0.46 ms, #160 and s6 0.59. It looks at the thread's log and at its folder by name at each prompt, and the first look at a file after a pause takes about 0.1 ms on Windows. Without both looks `climb/s7` (0fe6b67a) needs 0.45 ms, with them 0.57. Linux shows no difference (0.23 and 0.24 ms, 0.46 and 0.47). Two repairs did not pay: `GetFileAttributesExW` gains nothing, and both looks on the pool beside the turn's work give 0.52 ms for 0.04 ms more CPU.

**Windows can load what its first certificate check needs before there is a certificate.** A trial on c547db10 has it check a built-in certificate of nobody on the pool:

| | windows-step | with the lookup | after the lookup |
| --- | --- | --- | --- |
| hello to certificate checked, near server, ms | 14.97 | 11.73 | 15.48 |
| the same, server answers after 40 ms | 55.54 | 43.56 | 43.49 |
| CPU of a start with 1 turn, ms | 30.70 | 33.09 | 32.34 |
| private memory after it, MiB | 3.07 | 3.26 | 3.15 |

The built-in chain needs an RSA key and a revocation check without an address, else less is loaded: 2.1 to 3.0 ms are left of 16, against 4.3 to 5.6 with a single certificate.

**`usr/bin/bash.exe` gives the same as Git's launcher when it gets the same variables**: 0 real differences in 1,056 comparisons (32 commands, 11 environments, 3 Git folders, `climb/win/ways.py`). The Git folder's real path is needed, since the launcher resolves junctions. `MSYSTEM` is compiled into the launcher. Medians: `true` 37.1 to 26.4 ms, `ls | wc -l` 74.9 to 61.6, `git status` 67.7 to 52.5.

## S7 at 37d3b54, before `climb/s7-windows`

Medians of 5 plays on the PC, with the client named `t3-code`.

| | 0.1.0 | main | S7 |
| --- | --- | --- | --- |
| start to first request, ms | 54.9 | 45.4 | 45.0 |
| CPU of a start with 1 turn, ms | 38.0 | 34.6 | 33.0 |
| CPU of a coding turn, ms | 216 | 187 | 149 |
| CPU to build a long thread, ms | 1009 | 770 | 652 |
| CPU of a coding turn in a long thread, ms | 211 | 178 | 141 |
| resume of a long thread, prompt to first request, ms | 47.9 | 39.5 | 40.8 |
| private memory after the long thread is built, MiB | 5.91 | 4.58 | 4.43 |
| private memory, each of 5 threads, MiB | 3.25 | 3.18 | 3.11 |
| read / ls / grep, ms | 3.5 / 4.9 / 24.6 | 3.4 / 4.0 / 16.2 | 2.2 / 2.9 / 15.3 |
| find / write / edit, ms | 9.6 / 7.6 / 8.4 | 6.4 / 7.7 / 8.3 | 5.1 / 4.3 / 4.9 |
| bash, ms | 57.1 | 57.3 | 57.0 |

## The direct start of bash (#187)

A `bash` call with `true` takes 31.4 ms instead of 42.5, 4 calls 122 instead of 166. The CPU of cielR and all it starts goes from 36.7 to 28.9 ms per call, that of cielR alone from 3.3 to 5.0. The comparison after a turn takes 0.24 s, once per version of Git.

After about 3 hours with up to 10 of 12 processors in use, the PC's processor fell to 14% of its speed for half an hour. No number here is from that time. On a PC, look at `% Processor Performance` before and after a play.
