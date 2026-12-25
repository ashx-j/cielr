# What the L3 head (b58567e) still costs

Shares: perf on the sandbox bx_dvcfsmx6, whose loopback TCP is dearer than thinkpad2's, so ACK and recvfrom are too large here. ms = share x thinkpad2's CPU. Best case is my estimate, not a measurement.

## start

CPU on thinkpad2: main 8.41 ms, L3 6.04 ms (medians of 9 to 12). Elapsed, ms: ready 5.92 -> 4.56, first request 10.63 -> 8.80 (bare client 4.02 and 6.70). Without CPU it waits for the kernel's exec, the client's next line, and the pool's file reads.

| Cost left | % of L3's CPU | ms | How often | Best case, % | Why |
|---|---|---|---|---|---|
| runtime (tokio) in the loop | 15.5 | 0.94 | each wake; in long and resume also the pool's file reads | 14.0 | cold caches after each sleep; the signal and child drivers are 2 points of a stream |
| threads: clone, stacks, ends | 9.8 | 0.59 | 4 pool threads and a stdout thread per process | 6.8 | fewer threads at a start |
| lines from the client | 9.5 | 0.57 | each line; start: initialize, new, prompt | 6.6 | #101 works on it |
| TLS handshake and connect | 8.1 | 0.49 | 1 per process or thread | 7.2 | key exchange and 3 round trips are the floor |
| sleep and wake: epoll_pwait | 7.1 | 0.43 | each wake (526 in a turn, 1 per piece) | 6.4 | only the wakes for pool results can go |
| engine's own code | 5.9 | 0.36 | each event and each step | 4.7 | no single function above 1.5 points |
| hand-offs between threads: futex, eventfd | 5.6 | 0.34 | 84 pool trips in a turn, 1,777 in long on /dev/shm, 654 on a disk | 3.4 | fewer trips, notify after unlock |
| lines to the client: write | 5.3 | 0.32 | each line (about 700 in a turn) | 5.3 | joining lines of 1 read into 1 write needs your ruling |
| start of the process: exec, relocation, exit | 5.2 | 0.31 | 1 per process | 4.6 | exec of the kernel |
| recvfrom besides the ACK | 3.5 | 0.21 | each network read | 3.5 | 1 per piece is the floor |
| session log: encode, write, sync, load | 3.5 | 0.21 | each record and 1 load | 3.0 | every sync stays |
| ACK sent for each read (kernel) | 3.0 | 0.18 | each network read  | 3.0 | a later ACK can hold up a server that waits for it, so text could come later |
| sign-in and status files | 2.9 | 0.17 | each request reads the sign-in file, 1 status write | 2.0 | the file may change at any time, so the read stays |
| request: log read, encryption, writev | 2.8 | 0.17 | each request (11 in a turn) | 2.3 | log read, AES and 1 or more writev are the floor; huge pages for the piece are untested |
| root certificates | 2.3 | 0.14 | 1 per process | 1.8 | #97 |

## turn

CPU on thinkpad2: main 84.7 ms, L3 52.4 ms (medians of 9 to 12). Elapsed, ms: turn 117.9 -> 97.9, gaps without the bash step 32.9 on L3. Without CPU it waits for the command, the client's reading of the 637 KB edit line, 0.1 to 0.8 ms of thread wakes per round.

| Cost left | % of L3's CPU | ms | How often | Best case, % | Why |
|---|---|---|---|---|---|
| lines to the client: write | 17.2 | 9.02 | each line (about 700 in a turn) | 17.2 | joining lines of 1 read into 1 write needs your ruling |
| ACK sent for each read (kernel) | 15.5 | 8.13 | each network read  | 15.5 | a later ACK can hold up a server that waits for it, so text could come later |
| runtime (tokio) in the loop | 11.2 | 5.84 | each wake; in long and resume also the pool's file reads | 10.0 | cold caches after each sleep; the signal and child drivers are 2 points of a stream |
| sleep and wake: epoll_pwait | 8.2 | 4.27 | each wake (526 in a turn, 1 per piece) | 7.3 | only the wakes for pool results can go |
| recvfrom besides the ACK | 6.4 | 3.36 | each network read | 6.4 | 1 per piece is the floor |
| engine's own code | 6.2 | 3.24 | each event and each step | 4.9 | no single function above 1.5 points |
| commands it starts | 4.6 | 2.43 | 1 bash in a turn, 1 per thread in a fleet | 4.6 | not cielR's code |
| TLS decryption of answers | 3.9 | 2.02 | each record | 3.9 | AES-NI already, 1 record at a time |
| request: log read, encryption, writev | 3.3 | 1.71 | each request (11 in a turn) | 2.8 | log read, AES and 1 or more writev are the floor; huge pages for the piece are untested |
| events: SSE and JSON parse | 2.9 | 1.52 | each event | 2.3 | near the floor since #71 and #81 |
| grep, find, walk | 2.4 | 1.27 | 3 greps and 1 find in a turn | 2.2 | open, read, close per file are the floor |
| paths: private files, symlinks, approvals | 2.0 | 1.06 | 172 openat2 in a turn | 1.4 |  |
| lines to the client: JSON and queue | 1.9 | 0.99 | each line | 1.3 | the 300 KB diff is most of it |
| lines from the client | 1.8 | 0.95 | each line; start: initialize, new, prompt | 1.3 | #101 works on it |
| hand-offs between threads: futex, eventfd | 1.6 | 0.86 | 84 pool trips in a turn, 1,777 in long on /dev/shm, 654 on a disk | 1.0 | fewer trips, notify after unlock |

## build

CPU on thinkpad2: main 907.8 ms, L3 406.4 ms (medians of 9 to 12).

| Cost left | % of L3's CPU | ms | How often | Best case, % | Why |
|---|---|---|---|---|---|
| request: log read, encryption, writev | 29.8 | 121.07 | each request (11 in a turn) | 25.3 | log read, AES and 1 or more writev are the floor; huge pages for the piece are untested |
| lines to the client: write | 13.4 | 54.54 | each line (about 700 in a turn) | 13.4 | joining lines of 1 read into 1 write needs your ruling |
| runtime (tokio) in the loop | 11.2 | 45.64 | each wake; in long and resume also the pool's file reads | 10.1 | cold caches after each sleep; the signal and child drivers are 2 points of a stream |
| engine's own code | 5.8 | 23.49 | each event and each step | 4.6 | no single function above 1.5 points |
| lines from the client | 5.7 | 23.33 | each line; start: initialize, new, prompt | 4.0 | #101 works on it |
| sleep and wake: epoll_pwait | 5.1 | 20.81 | each wake (526 in a turn, 1 per piece) | 4.6 | only the wakes for pool results can go |
| ACK sent for each read (kernel) | 5.0 | 20.44 | each network read  | 5.0 | a later ACK can hold up a server that waits for it, so text could come later |
| recvfrom besides the ACK | 4.6 | 18.74 | each network read | 4.6 | 1 per piece is the floor |
| hand-offs between threads: futex, eventfd | 3.9 | 15.81 | 84 pool trips in a turn, 1,777 in long on /dev/shm, 654 on a disk | 2.3 | fewer trips, notify after unlock |
| TLS decryption of answers | 3.4 | 13.66 | each record | 3.4 | AES-NI already, 1 record at a time |
| session log: encode, write, sync, load | 2.3 | 9.27 | each record and 1 load | 1.9 | every sync stays |
| grep, find, walk | 2.2 | 8.94 | 3 greps and 1 find in a turn | 2.0 | open, read, close per file are the floor |
| events: SSE and JSON parse | 1.8 | 7.27 | each event | 1.4 | near the floor since #71 and #81 |
| lines to the client: JSON and queue | 1.7 | 7.07 | each line | 1.2 | the 300 KB diff is most of it |
| read, write, edit of files | 1.1 | 4.67 | each file tool | 0.9 | #99 |

## resume

CPU on thinkpad2: main 42.1 ms, L3 21.7 ms (medians of 9 to 12). Elapsed, ms: first request 15.3 -> 8.7. Without CPU it waits for the log read and the server's reading of the body.

| Cost left | % of L3's CPU | ms | How often | Best case, % | Why |
|---|---|---|---|---|---|
| request: log read, encryption, writev | 28.9 | 6.26 | each request (11 in a turn) | 24.5 | log read, AES and 1 or more writev are the floor; huge pages for the piece are untested |
| runtime (tokio) in the loop | 19.4 | 4.20 | each wake; in long and resume also the pool's file reads | 17.4 | cold caches after each sleep; the signal and child drivers are 2 points of a stream |
| sleep and wake: epoll_pwait | 7.4 | 1.61 | each wake (526 in a turn, 1 per piece) | 6.7 | only the wakes for pool results can go |
| hand-offs between threads: futex, eventfd | 6.0 | 1.29 | 84 pool trips in a turn, 1,777 in long on /dev/shm, 654 on a disk | 3.6 | fewer trips, notify after unlock |
| threads: clone, stacks, ends | 5.1 | 1.10 | 4 pool threads and a stdout thread per process | 3.5 | fewer threads at a start |
| lines from the client | 4.8 | 1.03 | each line; start: initialize, new, prompt | 3.3 | #101 works on it |
| TLS handshake and connect | 4.8 | 1.03 | 1 per process or thread | 4.3 | key exchange and 3 round trips are the floor |
| session log: encode, write, sync, load | 3.6 | 0.77 | each record and 1 load | 3.0 | every sync stays |
| engine's own code | 3.6 | 0.77 | each event and each step | 2.9 | no single function above 1.5 points |
| ACK sent for each read (kernel) | 3.0 | 0.65 | each network read  | 3.0 | a later ACK can hold up a server that waits for it, so text could come later |
| lines to the client: write | 2.1 | 0.45 | each line (about 700 in a turn) | 2.1 | joining lines of 1 read into 1 write needs your ruling |
| start of the process: exec, relocation, exit | 1.8 | 0.39 | 1 per process | 1.6 | exec of the kernel |
| lines to the client: JSON and queue | 1.8 | 0.39 | each line | 1.3 | the 300 KB diff is most of it |
| sign-in and status files | 1.2 | 0.26 | each request reads the sign-in file, 1 status write | 0.8 | the file may change at any time, so the read stays |
| events: SSE and JSON parse | 0.9 | 0.19 | each event | 0.7 | near the floor since #71 and #81 |

## Request path of `long` on thinkpad2

176 MB in 92 requests, /dev/shm, 12 sampled plays. 1 sample per ms.

| Step | ms | ns per KB | Floor, ns per KB |
|---|---|---|---|
| AES-256-GCM (ring) | 55.6 | 323 | 430 to 520 (openssl) |
| writev: copy and TCP | 48.6 | 282 | 280 to 370 |
| read of the log and images | 19.9 | 115 | 140 |
| base64 of images | 15.7 | 91 | needed while images are stored raw |
| copy into the TLS record | 10.8 | 63 | rustls needs it |
| other system calls | 11.7 | 68 |  |
| our code: heap, zeroing, checksum, moves | 38.7 | 225 |  |
| **All** | 201.0 | 1167 | |
