# What 5x less than release 0.1.0 would take

Numbers of the exam. "Now" is an estimate for 545c2f96, whose exam still runs.

| | 0.1.0 | merged | 3a, exam | now | 5x |
|---|---|---|---|---|---|
| Each of 5 open threads, PSS, MiB | 2.10 | 1.20 | 1.20 | about 0.95 | 0.42 |
| 1 thread alone, MiB | 8.16 | 4.22 | 3.27 | | 1.63 |
| CPU over all scripted work, ms | 2,900 | 2,520 | 2,285 | about 2,050 | 580 |
| Start to first request, ms above a floor of 3.58 | 2.66 | 2.33 | 1.49 | | 0.53 |
| Replayed turn, ms above a floor of 7.63 | 38.6 | 32.9 | 20.3 | | 7.7 |
| Resume to first request, ms above a floor of 7.21 | 20.0 | 16.8 | 9.9 | | 4.0 |

Known floors: the bodies (346 MB) cost at least 219 ms of CPU, 6,000 paced pieces 246 to 456 ms on top. 77% of the paced pieces are tool arguments.

- `costs-mix.md`: where level 3's CPU goes in the exam's mix.
- `tool-table.md`: what 1 call of each tool costs in 3 real folders, and in which step.
- `tool-table-s6.md`: the same for climb/s6 against main and 0.1.0.
- `windows.md`: the same on a real Windows PC, with starts, memory, the disk and the virus scanner.
- `inventory.md`, `inventory-2.md`: what an open thread holds.
- `live-plan.md`: the WebSocket mode that sends only new items.
- `array-form.md`: why cielR still reads structs from JSON arrays too, by type and sender.
- `final-against-main.md`: what the last level does differently from main and from S7, and why.
- `climb-log.md`: every attempt so far, also the rejected ones.
- `l3-findings.md`, `costs-l3.md`: older details of level 3.
