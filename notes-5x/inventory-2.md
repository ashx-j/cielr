# Second inventory: open threads of level 3b (25 Dec 2026)

Level 3b at 3bf8675d. GitHub's runners. The shared part uses a function list recorded for the same code (run 51813215283), because the list in 3bf8675d does not fit it. Tools and raw results: `inv2-tools/`. Proof builds: branch `climb/inventory-2-all`.

## Each of 5 open threads, KiB

| | exam | with 2 MCP servers |
|---|---|---|
| own memory | 408 | 456 on sockets, 469 on pipes |
| share of the program | 816 of 4,080 | 854 of 4,272 |
| PSS | 1,224 | 1,308 |

### Own memory (snapshots of 5 threads, pipes)

| | exam | with 2 MCP servers |
|---|---|---|
| heap | 294 | 361 |
| worker threads' stacks | 52 | 45 |
| main stack | 34 | 36 |
| stdin thread's stack (pipes only) | 12 | 12 |
| stdout thread's stack | 4 | 4 |
| written program data, thread data | 12 | 12 |

### Heap by owner, with the free blocks beside each owner's own (build with an allocation log)

| | exam | with 2 MCP servers |
|---|---|---|
| root certificates | 83 | 81 |
| free pages kept | 56 | 54 |
| signal table (#129) | 31 | 31 |
| tokio, the rest | 26 | 25 |
| TLS configuration | 22 | 23 |
| connections and TLS sessions | 19 | 47 |
| stdin and stdout | 13 | 12 |
| prompt and tools as JSON | 12 | 16 |
| heads of chunks | 12 | 12 |
| log of the thread | 12 | 11 |
| sign-in, models, catalog | 5 | 4 |
| MCP servers | 1 | 36 |
| other | 6 | 6 |

Page tables are 64 to 72 KiB for each process. PSS does not count them. Sockets were not measured.

### Program in memory after 2 turns, KiB (each of 5 pays a fifth)

| | exam | with 2 MCP servers |
|---|---|---|
| cielR | 1,220 | 1,293 |
| constants | 818 | 818 |
| Rust's standard library | 565 | 562 |
| TLS | 473 | 461 |
| tokio | 323 | 374 |
| serde | 303 | 351 |
| regex and globs | 214 | 252 |
| the rest | about 155 | about 150 |

148 KiB of the constants are ring's P-256 table.
