# What level 3 (ca3828b5) still costs, in the exam's mix

perf (cpu-clock, 1 sample per 0.1 ms) on 1 GitHub runner (EPYC 7763, no hardware counters), symbols and frame pointers. Run 51793224087.
Shares of level 3's CPU in the exam's mix, estimated from the exam's CPU of 0.1.0 and the lab's ratios: paced turn 47%, long build 38%, fast turn 6.5%, fleet 4%, resume 3%, start 1.5%.
The kernel's network costs include the runner's firewall (a quarter of each ACK).

## All of the exam's CPU

```
{'turn+pace': '46.9%', 'build': '37.9%', 'turn': '6.5%', 'fleet': '4.1%', 'resume': '3.1%', 'start': '1.5%'}
                                    exam CPU  turn+pace      build       turn     resume      start
ACK for each read                      19.2%      31.5%       7.2%      17.2%       3.4%       5.2%
epoll_pwait: sleep and wake             8.9%      11.6%       5.8%      12.0%       2.8%       4.1%
request: writev                         6.8%       0.6%      15.4%       1.2%      15.7%       1.8%
grep, find, walk                        5.9%       4.0%       8.9%       7.8%       0.0%       0.0%
request: rest                           5.7%       0.9%      12.2%       1.6%      14.9%       2.4%
tokio                                   5.1%       6.7%       3.1%       5.7%       3.4%       6.5%
request: read of the log                4.8%       1.5%       8.9%       2.6%      14.0%       3.2%
TLS decryption                          4.7%       7.0%       2.1%       6.1%       1.1%       2.9%
recvfrom without the ACK                4.7%       6.4%       2.4%       8.2%       1.0%       1.6%
request: AES                            4.6%       0.6%      10.1%       1.1%      14.2%       0.1%
client line: JSON                       4.2%       4.1%       4.0%       4.4%       3.1%       8.3%
write of a client line                  4.2%       4.4%       4.3%       4.4%       1.7%       3.3%
engine                                  3.1%       3.6%       2.2%       3.7%       2.5%       5.0%
hand-offs: futex, eventfd               2.9%       1.4%       4.2%       2.3%       6.4%       6.5%
HTTP chunks and SSE lines               2.9%       4.1%       1.4%       3.9%       0.8%       1.2%
read, write, edit                       2.5%       2.6%       2.1%       5.0%       0.8%       0.0%
paths: private files, approvals         2.4%       2.6%       1.7%       4.3%       1.5%       4.8%
event JSON                              2.4%       3.1%       1.6%       3.4%       0.9%       1.3%
session log                             1.1%       0.8%       1.1%       1.4%       4.0%       2.7%
other                                   0.8%       0.6%       0.3%       0.8%       1.5%       7.7%
connect and handshake                   0.6%       0.3%       0.3%       0.6%       1.7%       7.3%
client's lines                          0.4%       0.7%       0.2%       0.2%       0.1%       0.4%
threads: start and stop                 0.4%       0.2%       0.1%       0.5%       1.3%       5.7%
exec, exit                              0.4%       0.3%       0.1%       0.5%       0.7%       3.5%
certificates and TLS setup              0.3%       0.0%       0.1%       0.0%       1.3%       7.7%
prompt, skills, MCP                     0.3%       0.1%       0.1%       0.3%       0.4%       5.7%
child process                           0.2%       0.4%       0.0%       0.7%       0.0%       0.1%
sign-in, status files                   0.2%       0.1%       0.2%       0.1%       0.5%       1.2%
```

## Paced turn (47% of the CPU headline)

| Cost | Share | ms | Made of | Of all CPU |
|---|---|---|---|---|
| ACK for each read | 31.5% | 37.15 | recvfrom 100% | 14.8% |
| epoll_pwait: sleep and wake | 11.6% | 13.65 | epoll_pwait 100% | 5.4% |
| TLS decryption | 7.0% | 8.24 | user 87%, (entry) 12%, (page fault) 1%, getrandom 0% | 3.3% |
| tokio | 6.7% | 7.91 | user 82%, (entry) 17%, (interrupt) 0%, close 0% | 3.1% |
| recvfrom without the ACK | 6.4% | 7.57 | recvfrom 100% | 3.0% |
| write of a client line | 4.4% | 5.14 | write 100% | 2.0% |
| client line: JSON | 4.1% | 4.89 | user 76%, madvise 10%, (page fault) 6%, (entry) 6% | 1.9% |
| HTTP chunks and SSE lines | 4.1% | 4.79 | user 96%, madvise 2%, (page fault) 1%, close 1% | 1.9% |
| grep, find, walk | 4.0% | 4.71 | user 27%, open 26%, read 20%, getdents64 11% | 1.9% |
| engine | 3.6% | 4.23 | user 94%, madvise 4%, (page fault) 2%, (entry) 0% | 1.7% |

## Long build (38% of the CPU headline)

| Cost | Share | ms | Made of | Of all CPU |
|---|---|---|---|---|
| request: writev | 15.4% | 67.99 | writev 100% | 5.8% |
| request: rest | 12.2% | 54.14 | user 75%, (entry) 8%, futex 6%, madvise 4% | 4.6% |
| request: AES | 10.1% | 44.64 | user 92%, (page fault) 8%, (interrupt) 0% | 3.8% |
| grep, find, walk | 8.9% | 39.56 | user 31%, open 25%, read 22%, getdents64 8% | 3.4% |
| request: read of the log | 8.9% | 39.42 | read 31%, (page fault) 29%, pread64 17%, (entry) 8% | 3.4% |
| ACK for each read | 7.2% | 31.71 | recvfrom 100% | 2.7% |
| epoll_pwait: sleep and wake | 5.8% | 25.48 | epoll_pwait 100% | 2.2% |
| write of a client line | 4.3% | 18.94 | write 100% | 1.6% |
| hand-offs: futex, eventfd | 4.2% | 18.50 | futex 58%, user 29%, (entry) 11%, fadvise64 0% | 1.6% |
| client line: JSON | 4.0% | 17.85 | user 63%, madvise 12%, (entry) 10%, (page fault) 7% | 1.5% |

## Turn: CPU inside the time that the model did not spend

| Cost | Share | ms | Made of |
|---|---|---|---|
| grep, find, walk | 23.9% | 4.46 | user 28%, open 26%, read 21%, getdents64 10% |
| read, write, edit | 15.3% | 2.86 | user 47%, (page fault) 13%, read 9%, write 8% |
| paths: private files, approvals | 12.5% | 2.33 | user 39%, readlink 33%, read 9%, (entry) 7% |
| request: read of the log | 7.3% | 1.36 | (page fault) 56%, pwrite64 17%, pread64 11%, (entry) 4% |
| hand-offs: futex, eventfd | 5.9% | 1.10 | futex 54%, user 24%, (entry) 19%, (page fault) 3% |
| client line: JSON | 5.0% | 0.94 | user 59%, (page fault) 33%, madvise 3%, futex 2% |
| session log | 4.0% | 0.75 | user 70%, munmap 7%, (entry) 7%, open 7% |
| request: writev | 3.5% | 0.65 | writev 99%, write 1% |
| request: rest | 3.3% | 0.61 | user 86%, (page fault) 11%, (entry) 2%, madvise 1% |
| request: AES | 3.0% | 0.57 | (page fault) 52%, user 48% |

## Resume: CPU until its first request

| Cost | Share | ms | Made of |
|---|---|---|---|
| request: read of the log | 17.6% | 0.97 | read 41%, (page fault) 26%, pread64 13%, (entry) 9% |
| request: AES | 15.6% | 0.86 | user 95%, (page fault) 5%, (interrupt) 0% |
| request: rest | 13.9% | 0.76 | user 76%, futex 8%, (entry) 6%, madvise 3% |
| request: writev | 12.3% | 0.68 | writev 100% |
| session log | 10.7% | 0.59 | user 100% |
| hand-offs: futex, eventfd | 6.6% | 0.36 | futex 47%, user 34%, (entry) 14%, write 2% |
| connect and handshake | 5.6% | 0.31 | user 26%, connect 23%, (page fault) 22%, socket 10% |
| threads: start and stop | 2.8% | 0.15 | clone 79%, munmap 8%, mmap 8%, mprotect 5% |
| engine | 2.4% | 0.13 | user 82%, (page fault) 18% |
| tokio | 2.0% | 0.11 | user 89%, (entry) 7%, (page fault) 4% |

## Start: CPU until its first request

| Cost | Share | ms | Made of |
|---|---|---|---|
| certificates and TLS setup | 10.4% | 0.28 | user 59%, (page fault) 22%, read 13%, newstat 3% |
| connect and handshake | 9.9% | 0.26 | user 46%, connect 36%, (page fault) 13%, sendto 3% |
| prompt, skills, MCP | 7.8% | 0.20 | open 38%, user 30%, (page fault) 11%, newstat 5% |
| client line: JSON | 7.5% | 0.20 | user 30%, (page fault) 19%, readlink 15%, clone 14% |
| threads: start and stop | 7.0% | 0.18 | clone 55%, mprotect 21%, mmap 17%, munmap 3% |
| paths: private files, approvals | 6.4% | 0.17 | user 48%, readlink 21%, (page fault) 13%, newlstat 11% |
| tokio | 6.3% | 0.17 | (page fault) 41%, user 33%, socketpair 10%, (entry) 6% |
| engine | 5.7% | 0.15 | user 70%, (page fault) 27%, madvise 1%, (entry) 1% |
| hand-offs: futex, eventfd | 5.5% | 0.14 | futex 42%, user 28%, (entry) 27%, (page fault) 4% |
| exec, exit | 4.5% | 0.12 | execve 47%, (fork) 14%, (page fault) 10%, mprotect 5% |

